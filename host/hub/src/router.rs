//! Hub facade, routed operation admission and watch publication.
//!
//! This module is the only place where grants, the registry, inventory, the
//! journal and adapters meet. Adapters never see grants, journal rows, session
//! aliases or public identifiers: they receive one exact [`NativeCommand`] or
//! one native approval/question reference after the Host has admitted the
//! operation.
//!
//! Admission order is fixed:
//!
//! 1. protocol version, before any disclosure or dispatch;
//! 2. device grant and operation right (unclassified operations are denied);
//! 3. checked instance and visibility generation;
//! 4. instance capability (a missing capability is a typed rejection);
//! 5. session alias, incarnation and scope proof;
//! 6. durable journal admission;
//! 7. exact incarnation fence immediately before the native call.
//!
//! A duplicate operation id with the same payload digest returns the recorded
//! receipt and never invokes the adapter again. A changed digest is a conflict.
//! Transport loss after dispatch is `Unknown`; a crash between admission and
//! receipt recovers as `Unknown`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::mpsc;

use crate::adapter::{AdapterError, AgentAdapter, AgentCandidate, AttachedInstance};

use crate::authority::{AuthorityBinding, AuthorityManager};
use crate::error::{HubError, HubResult};
use crate::grants::{Grant, Grants, PairingInvitation, PublicKeyRef};
use crate::inventory::Inventory;
use crate::isolation::{Isolation, IsolationConfig};
use crate::lock::StateLock;
use crate::registry::{RegisteredInstance, Registry};
use crate::store::{
    Admission, ApprovalAdmission, AttachmentRow, Availability, InstanceRow, JournalRow,
    JournalState, NewJournal, SessionRow, Store,
};
use crate::types::{
    approval_digest_v2, digest_hex, ApprovalRequest, Decision, DeviceId, HistoryCursor,
    HistoryMessage, NativeCommand, NativeSessionId, NativeTurnId, OperationKind, PublicApprovalId,
    PublicQuestionId, PublicSessionId, QuestionAnswer, QuestionRequest, QueueEntry, RejectCode,
    Rights, ScopeProof, ServiceMode, SessionPage, SessionSummary, StoreKind, TurnInput,
    VisibilityGeneration, CURRENT_PROTOCOL_VERSION,
};
use crate::util::{now_unix_ms, random_hex};

mod question;
mod wait;
pub(crate) use question::{question_guard, RoutedQuestionInventory};
mod watch;

/// Hub configuration.
#[derive(Clone, PartialEq, Eq)]
pub struct HubConfig {
    pub state_dir: PathBuf,
    pub protocol_version: u32,
}

impl fmt::Debug for HubConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HubConfig")
            .field("protocol_version", &self.protocol_version)
            .finish_non_exhaustive()
    }
}

impl HubConfig {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
            protocol_version: CURRENT_PROTOCOL_VERSION,
        }
    }
}

/// Where an operation is targeted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OperationTarget {
    /// Stable, authority-scoped logical Agent ID.
    Instance(String),
    /// Opaque public session id.
    Session(PublicSessionId),
    /// Resolve the exact target from an approval or question alias.
    Auto,
}

/// Typed operation input. The payload must agree with [`RoutedOperation::kind`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OperationPayload {
    None,
    Create {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preferred_session: Option<PublicSessionId>,
        cwd: Option<String>,
        workspace: Option<String>,
        preset: Option<String>,
    },
    ReadHistory {
        cursor: Option<HistoryCursor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cut: Option<HistoryCursor>,
        limit: usize,
        exact: Option<String>,
    },
    MessageReply {
        submitted: String,
    },
    SendText {
        text: String,
        images: Vec<crate::InputImage>,
    },
    Deliver {
        text: String,
        images: Vec<crate::InputImage>,
        mode: crate::DeliveryMode,
    },
    Steer {
        turn: String,
        text: String,
    },
    Interrupt {
        turn: Option<String>,
    },
    Fork {
        from_turn: Option<String>,
    },
    SetModel {
        model: String,
        effort: Option<String>,
    },
    Approval {
        public_id: PublicApprovalId,
        decision: Decision,
        digest_hex: String,
        version: i64,
    },
    Question {
        public_id: PublicQuestionId,
        answer: QuestionAnswer,
    },
    BatchQuestion(crate::question::BatchAnswer),
    CancelBatchQuestion(crate::question::BatchCancel),
    QueueEdit {
        item: String,
        text: String,
    },
    QueueRemove {
        item: String,
    },
    QueuePromote {
        item: String,
    },
    AttachmentOpen {
        attachment: String,
    },
    AttachmentPull {
        handle: String,
        offset: u64,
        len: u32,
    },
    AttachmentClose {
        handle: String,
    },
    ListModels,
    QueueList,
}

/// One client-minted routed operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutedOperation {
    pub operation_id: String,
    pub protocol_version: u32,
    pub target: OperationTarget,
    pub kind: OperationKind,
    pub payload: OperationPayload,
    pub deadline_ms: u64,
}

/// Terminal or in-flight state of a routed operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReceiptState {
    Admitted,
    Confirmed,
    Rejected,
    Unknown,
    Denied,
    FailedBeforeDispatch,
}

/// Durable receipt returned to the calling device.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OperationReceipt {
    pub operation_id: String,
    pub state: ReceiptState,
    pub instance: Option<String>,
    pub session: Option<PublicSessionId>,
    pub detail: Option<String>,
    pub result: Option<serde_json::Value>,
}

/// Public approval facts and digest, never the native guard.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutedApproval {
    pub approval_id: PublicApprovalId,
    pub session: PublicSessionId,
    pub tool_name: String,
    pub call_id: String,
    pub reason: String,
    pub version: i64,
    pub expires_at_unix_ms: i64,
    pub digest_hex: String,
    /// Public instance that owns the native approval.
    pub instance: String,
    /// Recorded decision token (`approve`/`reject`) while the outcome settles.
    pub decision: Option<String>,
}

/// Public question facts, never the native guard.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutedQuestion {
    pub question_id: PublicQuestionId,
    pub session: PublicSessionId,
    pub prompt: String,
    pub options: Vec<crate::types::QuestionOption>,
    pub allows_free_text: bool,
    pub answers: Option<usize>,
    pub version: i64,
    pub expires_at_unix_ms: i64,
    pub instance: String,
    pub answered: bool,
    pub digest_hex: String,
}

/// Committed source events mapped to public identifiers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoutedEvent {
    SessionUpserted {
        instance: String,
        session: PublicSessionId,
        title: String,
        stale: bool,
    },
    SessionWithdrawn {
        instance: String,
        session: PublicSessionId,
    },
    HistoryBatch {
        session: PublicSessionId,
        from: Option<HistoryCursor>,
        messages: Vec<HistoryMessage>,
        cursor: HistoryCursor,
    },
    HistoryReset {
        session: PublicSessionId,
        reason: String,
    },
    ApprovalRequested {
        instance: String,
        approval: RoutedApproval,
    },
    ApprovalResolved {
        approval: PublicApprovalId,
    },
    QuestionRequested {
        instance: String,
        question: RoutedQuestion,
    },
    QuestionResolved {
        question: PublicQuestionId,
    },
    QuestionsChanged {
        session: PublicSessionId,
    },
    QueueChanged {
        session: PublicSessionId,
        entries: Vec<QueueEntry>,
    },
    Live {
        session: PublicSessionId,
        attempt: String,
        update: crate::LiveUpdate,
    },
    /// Committed events were missed for one instance only; resynchronize from
    /// that source's authoritative history.
    Gap {
        instance: String,
        reason: String,
    },
}

/// Stream of routed events for one watch.
pub struct WatchHandle {
    pub baseline: Option<HistoryCursor>,
    pub events: mpsc::Receiver<RoutedEvent>,
}

impl fmt::Debug for WatchHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WatchHandle").finish_non_exhaustive()
    }
}

/// A source offered by discovery.
#[derive(Clone)]
pub struct DiscoveredSource {
    pub product_key: String,
    pub can_start: bool,
    pub candidate: AgentCandidate,
}

impl fmt::Debug for DiscoveredSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscoveredSource")
            .field("product_key", &self.product_key)
            .field("label", &self.candidate.label)
            .field("install", &self.candidate.install)
            .field("live", &self.candidate.live)
            .finish_non_exhaustive()
    }
}

/// One catalog row. Labels and capabilities are source data and therefore
/// require read rights.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogInstance {
    #[serde(rename = "agent_id")]
    pub public_id: String,
    #[serde(rename = "product")]
    pub product_key: String,
    #[serde(rename = "name")]
    pub label: String,
    #[serde(rename = "status")]
    pub availability: Availability,
    pub profile: String,
    pub conflict: bool,
    pub sessions: u64,
    pub clients: u64,
    pub last_seen_unix_ms: i64,
    pub current_instance_id: Option<String>,
    pub store: StoreKind,
    pub capabilities: Vec<String>,
    pub visibility_generation: u64,
    pub connected: bool,
    /// Owner sharing state. A device catalog only contains `true` rows; the
    /// local owner projection reports both.
    pub checked: bool,
}

/// Current incarnation details for the local owner only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerAgentIncarnation {
    pub current_instance_id: String,
    pub endpoint: String,
    pub started_at_unix_ms: i64,
}

/// Creation selection across eligible instances.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CatalogSelection {
    /// No eligible target; the client must report an actionable unavailable
    /// result instead of guessing.
    Unavailable,
    /// Exactly one eligible target can be used directly.
    Single(String),
    /// Multiple eligible targets require an explicit selection.
    Multiple,
}

/// Checked-instance catalog shared by every authorized device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    pub instances: Vec<CatalogInstance>,
    pub selection: CatalogSelection,
}

/// Display-safe service projection for the local owner's tray.
///
/// This is an in-process value. It never travels over a device connection and
/// contains no secret, path or endpoint material.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub mode: Option<ServiceMode>,
    pub authority: Option<String>,
    pub enrolled: bool,
    pub protocol_version: u32,
}

/// One visible session in a scoped list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibleSession {
    pub session_id: PublicSessionId,
    pub title: String,
    pub cwd: Option<String>,
    pub parent_session_id: Option<String>,
    pub updated_at_unix_ms: i64,
    pub stale: bool,
    pub verified_target: bool,
    pub running: bool,
    pub queued_prompts: u32,
    pub needs_confirmation: bool,
}

/// Scoped session list for one instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionList {
    pub instance: String,
    pub availability: Availability,
    pub visibility_generation: u64,
    pub sessions: Vec<VisibleSession>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentOpen {
    pub handle: String,
    pub media_type: String,
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentChunk {
    pub data: Vec<u8>,
    pub offset: u64,
    pub total_size: u64,
    pub final_chunk: bool,
    pub sha256: Option<Vec<u8>>,
}

/// Inventory refresh result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InventoryRefresh {
    pub instance: String,
    pub replaced_membership: bool,
    pub complete: bool,
    pub pages: usize,
    pub reason: String,
}

/// The Hub service.
pub struct Hub {
    config: HubConfig,
    store: Arc<Store>,
    authority: Arc<AuthorityManager>,
    grants: Arc<Grants>,
    registry: Arc<Registry>,
    inventory: Arc<Inventory>,
    isolation: Isolation,
    adapters: RwLock<BTreeMap<String, Arc<dyn AgentAdapter>>>,
    state_lock: Mutex<StateLock>,
    /// Broadcasts every authority switch so watches installed for the previous
    /// authority stop forwarding instead of delivering old-authority events
    /// into a connection that now belongs to the replacement authority.
    authority_changes: tokio::sync::broadcast::Sender<()>,
    closed: AtomicBool,
    agent_changes: tokio::sync::broadcast::Sender<String>,
    open_answers: question::OpenAnswers,
    grant_revocations: tokio::sync::watch::Sender<()>,
}

impl fmt::Debug for Hub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hub")
            .field("authority", &self.authority.current())
            .field("closed", &self.closed.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl Hub {
    /// Open the Hub with default isolation limits.
    pub fn open(config: HubConfig) -> HubResult<Arc<Self>> {
        Self::open_with_limits(config, IsolationConfig::default())
    }

    /// Open the Hub with explicit isolation limits.
    pub fn open_with_limits(config: HubConfig, limits: IsolationConfig) -> HubResult<Arc<Self>> {
        if config.protocol_version != CURRENT_PROTOCOL_VERSION {
            return Err(HubError::ProtocolMismatch {
                offered: config.protocol_version,
                expected: CURRENT_PROTOCOL_VERSION,
            });
        }
        std::fs::create_dir_all(&config.state_dir)?;
        let state_lock = StateLock::acquire(&config.state_dir)?;
        let store = Arc::new(Store::open(&config.state_dir.join("hub-state.sqlite"))?);
        let authority = Arc::new(AuthorityManager::new(&config.state_dir));
        let grants = Arc::new(Grants::new(store.clone()));
        let registry = Arc::new(Registry::new(store.clone()));
        let inventory = Arc::new(Inventory::new(store.clone()));
        let isolation = Isolation::new(limits);

        if let Some((stored_authority, stored_mode)) = store.persisted_authority()? {
            let authority_id = crate::types::AuthorityId::parse(stored_authority)
                .map_err(|_| HubError::InvalidRequest("stored authority is invalid".into()))?;
            let mode = match stored_mode.as_str() {
                "standalone" => ServiceMode::Standalone,
                _ => ServiceMode::Cloud,
            };
            authority.activate(authority_id.clone(), mode)?;
            registry.mark_all_offline(&authority_id)?;
        }

        Ok(Arc::new(Self {
            config,
            store,
            authority,
            grants,
            registry,
            inventory,
            isolation,
            adapters: RwLock::new(BTreeMap::new()),
            state_lock: Mutex::new(state_lock),
            authority_changes: tokio::sync::broadcast::channel(1).0,
            closed: AtomicBool::new(false),
            agent_changes: tokio::sync::broadcast::channel(32).0,
            open_answers: question::OpenAnswers::default(),
            grant_revocations: tokio::sync::watch::channel(()).0,
        }))
    }

    /// Configuration used by this Hub.
    pub fn config(&self) -> &HubConfig {
        &self.config
    }

    /// Durable operational store shared with the Host transport layer.
    pub(crate) fn store(&self) -> Arc<Store> {
        self.store.clone()
    }

    /// The active authority, if configured.
    pub fn authority(&self) -> Option<AuthorityBinding> {
        self.authority.current()
    }

    /// Select the service authority or switch to a different one.
    ///
    /// Switching clears live handles and per-instance budgets. Durable state
    /// stays namespaced, so switching back restores only that authority's own
    /// checked set and consent.
    pub fn set_authority(
        &self,
        authority: crate::types::AuthorityId,
        mode: ServiceMode,
    ) -> HubResult<AuthorityBinding> {
        self.ensure_open()?;
        let previous = self.authority.current();
        let binding = self.authority.activate(authority, mode)?;
        self.store
            .persist_authority(binding.authority.as_str(), binding.mode)?;
        if previous.as_ref() != Some(&binding) {
            self.registry.clear_live();
            self.isolation.reset();
            // Mark the *replaced* authority offline: its live handles are gone
            // and no watch may still publish its instances as available. Fail
            // every watch even when that durable update fails: an error must
            // not leave a forwarder publishing the old authority.
            let offline = previous
                .as_ref()
                .map(|previous| self.registry.mark_all_offline(&previous.authority))
                .transpose();
            self.open_answers.cancel_where(|_| true);
            let _ = self.authority_changes.send(());
            offline?;
        }
        Ok(binding)
    }

    /// Register one product adapter. Registration is build-time; there is no
    /// dynamic plugin loading.
    pub fn register_adapter(&self, adapter: Arc<dyn AgentAdapter>) -> HubResult<()> {
        self.ensure_open()?;
        let key = adapter.product_key().to_string();
        if key.is_empty() {
            return Err(HubError::InvalidRequest(
                "adapter product key is empty".into(),
            ));
        }
        let mut adapters = self
            .adapters
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if adapters.contains_key(&key) {
            return Err(HubError::InvalidRequest(
                "an adapter is already registered for this product".into(),
            ));
        }
        adapters.insert(key, adapter);
        Ok(())
    }

    /// Discover installed and running sources. Discovery is read-only and does
    /// not attach, approve or grant anything.
    pub async fn discover(&self) -> HubResult<Vec<DiscoveredSource>> {
        self.ensure_open()?;
        self.authority.require()?;
        let adapters = {
            let guard = self
                .adapters
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.values().cloned().collect::<Vec<_>>()
        };
        let mut found: Vec<DiscoveredSource> = Vec::new();
        let mut failure: Option<String> = None;
        for adapter in adapters {
            let keep_unavailable = adapter.keep_unavailable_candidates();
            match adapter.discover().await {
                Ok(candidates) => {
                    for candidate in candidates {
                        if !keep_unavailable
                            && matches!(
                                candidate.install,
                                crate::adapter::InstallState::NotInstalled
                                    | crate::adapter::InstallState::Unsupported
                            )
                        {
                            continue;
                        }
                        let source = DiscoveredSource {
                            product_key: adapter.product_key().to_string(),
                            can_start: adapter.can_start(&candidate),
                            candidate,
                        };
                        if let Some(existing) = found.iter_mut().find(|existing| {
                            existing.product_key == source.product_key
                                && existing.candidate.endpoint.fingerprint
                                    == source.candidate.endpoint.fingerprint
                        }) {
                            if !existing.candidate.live && source.candidate.live {
                                *existing = source;
                            }
                        } else {
                            found.push(source);
                        }
                    }
                }
                Err(error) => failure = Some(error.to_string()),
            }
        }
        if found.is_empty() {
            if let Some(error) = failure {
                return Err(HubError::Adapter(error));
            }
        }
        found.sort_by(|left, right| {
            left.product_key
                .cmp(&right.product_key)
                .then_with(|| left.candidate.label.cmp(&right.candidate.label))
        });
        Ok(found)
    }

    /// Attach one discovered source and register its verified incarnation.
    pub async fn attach(&self, source: &DiscoveredSource) -> HubResult<RegisteredInstance> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        if source.candidate.agent_key.is_empty() {
            return Err(HubError::IdentityUnstable);
        }
        let adapter = {
            let guard = self
                .adapters
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.get(&source.product_key).cloned()
        };
        let adapter = adapter
            .ok_or_else(|| HubError::Adapter("no adapter is registered for this product".into()))?;
        let attached = adapter.attach(&source.candidate).await.map_err(|error| {
            HubError::Adapter(format!(
                "source could not be attached ({})",
                error_kind(&error)
            ))
        })?;
        self.ensure_open()?;
        if self.authority.require()?.authority != binding.authority {
            return Err(HubError::StaleTarget);
        }
        let previous = self
            .agent_for_source(source)
            .and_then(|agent| self.attach_state(&agent));
        let registered = self
            .registry
            .register(
                &binding.authority,
                &source.product_key,
                adapter.display_name(),
                &source.candidate,
                attached,
            )
            .await?;
        if registered.availability == Availability::Conflict
            && previous != Some(Availability::Conflict)
        {
            let _ = self.agent_changes.send(registered.public_id.clone());
        }
        Ok(registered)
    }

    /// Look up the owner-local Agent for one discovered profile.
    pub fn agent_for_source(&self, source: &DiscoveredSource) -> Option<String> {
        let binding = self.authority.current()?;
        let candidate = &source.candidate;
        if candidate.agent_key.is_empty() {
            return None;
        }
        self.store
            .agent_by_key(
                binding.authority.as_str(),
                &source.product_key,
                &candidate.agent_key,
            )
            .ok()
            .flatten()
            .or_else(|| {
                self.store
                    .agent_by_key(
                        binding.authority.as_str(),
                        &source.product_key,
                        &format!("legacy:{}", candidate.registration_key),
                    )
                    .ok()
                    .flatten()
            })
            .map(|row| row.public_id)
    }

    pub async fn resolve_agent_conflict(&self, agent_id: &str) -> HubResult<()> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.registry
            .resolve_conflict(&binding.authority, agent_id)
            .await
    }

    pub fn has_source_incarnation(&self, agent_id: &str, source: &DiscoveredSource) -> bool {
        self.authority.current().is_some_and(|binding| {
            self.registry
                .has_incarnation(&binding.authority, agent_id, &source.candidate)
        })
    }

    pub fn shared_agent_count(&self) -> HubResult<u64> {
        let binding = self.authority.require()?;
        Ok(self.store.shared_agent_count(binding.authority.as_str())?)
    }

    pub fn session_agent_id(&self, session: &PublicSessionId) -> Option<String> {
        let binding = self.authority.current()?;
        self.store
            .session_by_public(binding.authority.as_str(), session.as_str())
            .ok()
            .flatten()
            .filter(|row| row.active && !row.agent_id.is_empty())
            .map(|row| row.agent_id)
    }

    pub(crate) fn agent_operations(
        &self,
        device: &DeviceId,
        agent_id: &str,
    ) -> HubResult<crate::CapabilitySet> {
        self.ensure_open()?;
        if agent_id.is_empty() {
            return Err(HubError::InvalidRequest("agent_id is required".into()));
        }
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Read) {
            return Err(HubError::RightDenied);
        }
        let row = self.registry.instance_row(&binding.authority, agent_id)?;
        if !row.checked {
            return Err(HubError::NotChecked);
        }
        if row.availability == Availability::Conflict {
            return Err(HubError::AgentConflict);
        }
        let attached = self
            .registry
            .live(&binding.authority, agent_id)?
            .ok_or(HubError::Offline)?;
        Ok(attached.capabilities.clone())
    }

    /// Convenience attach for callers that already hold a candidate.
    pub async fn attach_candidate(
        &self,
        product_key: &str,
        candidate: &AgentCandidate,
    ) -> HubResult<RegisteredInstance> {
        self.attach(&DiscoveredSource {
            product_key: product_key.to_string(),
            can_start: false,
            candidate: candidate.clone(),
        })
        .await
    }

    /// Enable or disable owner sharing for one instance.
    pub fn set_checked(&self, instance: &str, checked: bool) -> HubResult<VisibilityGeneration> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.registry
            .set_checked(&binding.authority, instance, checked)
    }

    /// Grant or withdraw wider-store consent for this authority.
    pub fn set_store_consent(&self, store_id: &str, granted: bool) -> HubResult<()> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.registry
            .set_store_consent(&binding.authority, store_id, granted)
    }

    fn project_agent(
        &self,
        authority: &crate::types::AuthorityId,
        row: crate::store::InstanceRow,
    ) -> HubResult<CatalogInstance> {
        let mut capabilities = row
            .capabilities
            .iter()
            .map(|kind| kind.wire_code().to_string())
            .collect::<Vec<_>>();
        let live = self.registry.live(authority, &row.public_id)?;
        if let Some(attached) = live.as_ref() {
            capabilities.extend(attached.features.names().into_iter().map(str::to_string));
        }
        let connected = live.is_some();
        let sessions = self
            .inventory
            .visible_sessions(authority.as_str(), &row)?
            .len() as u64;
        Ok(CatalogInstance {
            public_id: row.public_id,
            product_key: row.product_key,
            label: row.label,
            availability: row.availability,
            profile: row.profile,
            conflict: row.availability == Availability::Conflict,
            sessions,
            clients: 0,
            last_seen_unix_ms: row.last_seen_unix_ms,
            current_instance_id: connected.then_some(row.incarnation),
            store: row.store,
            capabilities,
            visibility_generation: row.visibility_generation,
            connected,
            checked: row.checked,
        })
    }

    /// Catalog of checked Agents for an authorized device.
    pub fn catalog(&self, device: &DeviceId) -> HubResult<Catalog> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Read) {
            return Err(HubError::RightDenied);
        }
        let instances = self
            .registry
            .checked(&binding.authority)?
            .into_iter()
            .map(|row| self.project_agent(&binding.authority, row))
            .collect::<HubResult<Vec<_>>>()?;
        let mut eligible = instances
            .iter()
            .filter(|agent| agent.connected)
            .map(|agent| agent.public_id.clone())
            .collect::<Vec<_>>();
        let selection = match eligible.len() {
            0 => CatalogSelection::Unavailable,
            1 => CatalogSelection::Single(eligible.remove(0)),
            _ => CatalogSelection::Multiple,
        };
        Ok(Catalog {
            instances,
            selection,
        })
    }

    /// Local owner projection of every registered instance.
    ///
    /// The Tauri tray is the local owner process, not a paired device. It needs
    /// to render discovery and the shared checked set, including unchecked
    /// instances, without holding a grant. **This projection is local-only**:
    /// it must never be wired to a device request path. Device access always
    /// goes through [`Hub::catalog`], which requires an active grant with read
    /// rights.
    pub fn owner_catalog(&self) -> HubResult<Vec<CatalogInstance>> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let mut rows = self.registry.rows(&binding.authority)?;
        rows.sort_by(|left, right| {
            left.label
                .cmp(&right.label)
                .then_with(|| left.public_id.cmp(&right.public_id))
        });
        rows.into_iter()
            .map(|row| self.project_agent(&binding.authority, row))
            .collect()
    }

    pub fn owner_agent_incarnation(
        &self,
        agent_id: &str,
    ) -> HubResult<Option<OwnerAgentIncarnation>> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let row = self.registry.instance_row(&binding.authority, agent_id)?;
        Ok(row
            .current_endpoint
            .zip(row.started_at_unix_ms)
            .map(|(descriptor, started_at)| {
                let endpoint = self
                    .adapters
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .get(&row.product_key)
                    .and_then(|adapter| adapter.endpoint_label())
                    .unwrap_or_else(|| {
                        if descriptor.starts_with("unix:") {
                            "Unix socket"
                        } else if descriptor.starts_with("tcp:") {
                            "TCP endpoint"
                        } else {
                            "Local connector"
                        }
                    });
                OwnerAgentIncarnation {
                    current_instance_id: row.incarnation,
                    endpoint: endpoint.into(),
                    started_at_unix_ms: started_at,
                }
            }))
    }

    pub fn forget_agent(&self, agent_id: &str) -> HubResult<()> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.registry.forget(&binding.authority, agent_id)
    }

    /// Local owner view of one checked instance's visible sessions.
    ///
    /// Local-only, exactly like [`Hub::owner_catalog`].
    pub fn owner_sessions(&self, instance: &str) -> HubResult<SessionList> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.session_list_for(&binding, instance)
    }

    /// Resolve a native session within one checked owner's source instance.
    ///
    /// Local fixture producers use this after seeding a session through DSH.
    /// The public alias remains tied to the selected runtime incarnation.
    pub fn owner_session_for_native(
        &self,
        instance: &str,
        native_id: &str,
    ) -> HubResult<PublicSessionId> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let row = self.registry.instance_row(&binding.authority, instance)?;
        let session = self
            .store()
            .session_by_native(binding.authority.as_str(), &row.registration, native_id)?
            .filter(|session| {
                row.checked && session.active && session.incarnation == row.incarnation
            })
            .ok_or(HubError::SessionNotFound)?;
        Ok(PublicSessionId::from_hex(session.public_id)?)
    }

    /// Display-safe service status for the tray. No secrets or paths.
    pub fn service_status(&self) -> ServiceStatus {
        let binding = self.authority.current();
        ServiceStatus {
            mode: binding.as_ref().map(|binding| binding.mode),
            authority: binding
                .as_ref()
                .map(|binding| binding.authority.as_str().to_string()),
            enrolled: binding.is_some(),
            protocol_version: self.config.protocol_version,
        }
    }

    /// Current availability of one instance for the local tray.
    pub fn attach_state(&self, instance: &str) -> Option<Availability> {
        let binding = self.authority.current()?;
        self.registry
            .instance_row(&binding.authority, instance)
            .ok()
            .map(|row| row.availability)
    }

    /// Scoped session list for one checked instance.
    pub fn sessions(&self, device: &DeviceId, instance: &str) -> HubResult<SessionList> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Read) {
            return Err(HubError::RightDenied);
        }
        self.session_list_for(&binding, instance)
    }

    /// Shared authorization path for attachment opens.
    ///
    /// Both the durable cache lookup and the native materialization path must
    /// prove the same facts: a live attach grant, an active non-stale session,
    /// a checked instance, inventory visibility (including shared-store
    /// consent) and a live adapter registration. Keeping this in one place
    /// prevents a cache hit from bypassing a check that the full path enforces.
    /// Read-only grants must never reach native attachment bytes.
    pub(crate) async fn attachment_target(
        &self,
        device: &DeviceId,
        session_id: &str,
    ) -> HubResult<(
        crate::authority::AuthorityBinding,
        crate::grants::Grant,
        crate::store::InstanceRow,
        crate::store::SessionRow,
        std::sync::Arc<crate::adapter::AttachedInstance>,
    )> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        // Attachment open, pull and close are all `Right::Attach` operations.
        // A read grant only exposes session metadata and history; it must not
        // open a native attachment handle or materialize its bytes.
        if !grant.rights.allows(crate::types::Right::Attach) {
            return Err(HubError::RightDenied);
        }
        let session = self
            .store
            .session_by_public(binding.authority.as_str(), session_id)?
            .ok_or(HubError::SessionNotFound)?;
        if !session.active || session.stale {
            return Err(HubError::StaleTarget);
        }
        let instance = self.instance_for_session(&binding.authority, &session)?;
        if !instance.checked {
            return Err(HubError::NotChecked);
        }
        if !self
            .inventory
            .is_visible(binding.authority.as_str(), &instance, &session)?
        {
            return Err(HubError::ScopeDenied);
        }
        let attached = self
            .registry
            .live(&binding.authority, &instance.public_id)?
            .ok_or(HubError::InstanceUnavailable)?;
        Ok((binding, grant, instance, session, attached))
    }

    /// Public instance that owns one visible session.
    pub fn session_instance(&self, device: &str, session_id: &str) -> HubResult<String> {
        let device = DeviceId::parse(device)?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, &device)?;
        if !grant.rights.allows(crate::types::Right::Read) {
            return Err(HubError::RightDenied);
        }
        let session = self
            .store
            .session_by_public(binding.authority.as_str(), session_id)?
            .ok_or(HubError::SessionNotFound)?;
        let instance = self.instance_for_session(&binding.authority, &session)?;
        Ok(instance.public_id)
    }

    pub async fn attachment_open(
        &self,
        device: &DeviceId,
        session_id: &str,
        reference: &crate::NativeAttachmentRef,
    ) -> HubResult<AttachmentOpen> {
        let (binding, grant, instance, session, attached) =
            self.attachment_target(device, session_id).await?;
        if !attached
            .connection
            .supports(&crate::types::OperationKind::AttachmentOpen)
        {
            return Err(HubError::Unsupported);
        }
        let opened = attached
            .connection
            .open_attachment(&NativeSessionId(session.native_id.clone()), reference)
            .await
            .map_err(|error| match error {
                crate::adapter::AdapterError::Unsupported => HubError::Unsupported,
                error => HubError::AttachmentRejected(error.to_string()),
            })?;
        let handle = random_hex(16);
        self.store.insert_attachment(
            binding.authority.as_str(),
            &handle,
            &grant.grant_id,
            &instance.registration,
            &instance.incarnation,
            &session.public_id,
            &opened.native_handle,
            instance.visibility_generation,
        )?;
        Ok(AttachmentOpen {
            handle,
            media_type: opened.media_type,
            name: opened.name,
            size: opened.size,
        })
    }

    pub async fn attachment_pull(
        &self,
        device: &DeviceId,
        handle: &str,
        offset: u64,
        max_bytes: u32,
    ) -> HubResult<AttachmentChunk> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Attach) {
            return Err(HubError::RightDenied);
        }
        let row = self
            .store
            .attachment(binding.authority.as_str(), handle)?
            .ok_or(HubError::AttachmentNotFound)?;
        if row.grant_id != grant.grant_id || !row.open {
            return Err(HubError::ScopeDenied);
        }
        let (_, _, instance, _, attached) =
            self.attachment_target(device, &row.public_session).await?;
        if instance.incarnation != row.incarnation
            || instance.visibility_generation != row.generation
        {
            return Err(HubError::StaleTarget);
        }
        let chunk = attached
            .connection
            .pull_attachment(&row.native_handle, offset, max_bytes)
            .await
            .map_err(|error| match error {
                crate::adapter::AdapterError::Unsupported => HubError::Unsupported,
                error => HubError::AttachmentRejected(error.to_string()),
            })?;
        Ok(AttachmentChunk {
            data: chunk.data,
            offset: chunk.offset,
            total_size: chunk.total_size,
            final_chunk: chunk.final_chunk,
            sha256: chunk.sha256,
        })
    }

    /// Close one leaked native attachment handle without a device grant.
    ///
    /// This is the maintenance seam for rows that a crash or cancelled task
    /// left open past the attachment TTL. It still requires the same adapter
    /// incarnation that opened the handle before calling the native close, and
    /// always clears the local `open` flag.
    pub(crate) async fn reap_attachment(
        &self,
        authority: &crate::types::AuthorityId,
        handle: &str,
    ) -> HubResult<()> {
        self.ensure_open()?;
        let Some(row) = self.store.attachment(authority.as_str(), handle)? else {
            return Ok(());
        };
        if !row.open {
            return Ok(());
        }
        if let Ok(Some(instance)) = self
            .store
            .instance_by_registration(authority.as_str(), &row.registration)
        {
            if instance.incarnation == row.incarnation {
                if let Ok(Some(attached)) = self.registry.live(authority, &instance.public_id) {
                    let _ = attached
                        .connection
                        .close_attachment(&row.native_handle, true)
                        .await;
                }
            }
        }
        self.store.close_attachment(authority.as_str(), handle)?;
        Ok(())
    }

    pub async fn attachment_close(
        &self,
        device: &DeviceId,
        handle: &str,
        cancel: bool,
    ) -> HubResult<()> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Attach) {
            return Err(HubError::RightDenied);
        }
        let row = self
            .store
            .attachment(binding.authority.as_str(), handle)?
            .ok_or(HubError::AttachmentNotFound)?;
        if row.grant_id != grant.grant_id {
            return Err(HubError::ScopeDenied);
        }
        if row.open {
            if let Ok(Some(instance)) = self
                .store
                .instance_by_registration(binding.authority.as_str(), &row.registration)
            {
                if instance.incarnation == row.incarnation {
                    if let Ok(Some(attached)) =
                        self.registry.live(&binding.authority, &instance.public_id)
                    {
                        let _ = attached
                            .connection
                            .close_attachment(&row.native_handle, cancel)
                            .await;
                    }
                }
            }
            self.store
                .close_attachment(binding.authority.as_str(), handle)?;
        }
        Ok(())
    }

    fn instance_for_session(
        &self,
        authority: &crate::types::AuthorityId,
        session: &crate::store::SessionRow,
    ) -> HubResult<crate::store::InstanceRow> {
        self.store
            .instances(authority.as_str())?
            .into_iter()
            .find(|row| row.registration == session.registration)
            .ok_or(HubError::InstanceUnavailable)
    }

    fn session_list_for(
        &self,
        binding: &AuthorityBinding,
        instance: &str,
    ) -> HubResult<SessionList> {
        let row = self.registry.instance_row(&binding.authority, instance)?;
        if !row.checked {
            return Err(HubError::NotChecked);
        }
        let online = row.availability == Availability::Online;
        let visible = self
            .inventory
            .visible_sessions(binding.authority.as_str(), &row)?;
        let needing_confirmation = if online {
            self.store
                .sessions_needing_confirmation(binding.authority.as_str())?
        } else {
            std::collections::BTreeSet::new()
        };
        let mut sessions = Vec::with_capacity(visible.len());
        for session in visible {
            sessions.push(VisibleSession {
                session_id: PublicSessionId::from_hex(session.public_id.clone())?,
                title: session.title,
                cwd: session.cwd,
                parent_session_id: session.parent_session_id,
                updated_at_unix_ms: session.updated_at_unix_ms,
                stale: session.stale,
                verified_target: session.verified_target,
                running: online && session.running,
                queued_prompts: if online { session.queued_prompts } else { 0 },
                needs_confirmation: needing_confirmation.contains(&session.public_id),
            });
        }
        Ok(SessionList {
            instance: row.public_id,
            availability: row.availability,
            visibility_generation: row.visibility_generation,
            sessions,
        })
    }

    /// Fetch and reconcile the inventory of one checked instance.
    ///
    /// A complete final page replaces membership, including empty. A partial
    /// page or timeout keeps the previous membership marked stale. A page
    /// captured before an uncheck or recheck is ignored.
    pub async fn refresh_inventory(&self, instance: &str) -> HubResult<InventoryRefresh> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let row = self.registry.instance_row(&binding.authority, instance)?;
        if !row.checked {
            return Err(HubError::NotChecked);
        }
        let attached = self
            .registry
            .live(&binding.authority, instance)?
            .ok_or(HubError::Offline)?;
        if !attached.connection.supports(&OperationKind::ListSessions) {
            return Err(HubError::Unsupported);
        }
        let _refresh = self.isolation.try_begin_refresh(instance)?;
        let generation = row.visibility_generation;
        let mut summaries = Vec::new();
        let mut complete = false;
        let mut pages = 0usize;
        let mut cursor: Option<String> = None;
        loop {
            if pages >= self.isolation.config().max_inventory_pages {
                break;
            }
            let call = attached.connection.list_sessions(cursor.clone());
            match tokio::time::timeout(self.isolation.inventory_deadline(), call).await {
                Err(_) => break,
                Ok(Err(AdapterError::Unsupported)) => return Err(HubError::Unsupported),
                Ok(Err(_)) => break,
                Ok(Ok(page)) => {
                    pages += 1;
                    summaries.extend(page.sessions);
                    let finished = page.completeness == crate::types::Completeness::Complete;
                    cursor = page.next_cursor;
                    if finished || cursor.is_none() {
                        complete = finished;
                        break;
                    }
                }
            }
        }
        let page = SessionPage {
            sessions: summaries,
            next_cursor: cursor,
            completeness: if complete {
                crate::types::Completeness::Complete
            } else {
                crate::types::Completeness::Partial
            },
        };
        let apply =
            self.inventory
                .apply_page(binding.authority.as_str(), &row, generation, &page)?;
        let observed = if apply.replaced {
            Availability::Online
        } else {
            Availability::Stale
        };
        self.store
            .set_inventory_state(binding.authority.as_str(), &row, observed)?;
        Ok(InventoryRefresh {
            instance: instance.to_string(),
            replaced_membership: apply.replaced,
            complete: complete && apply.replaced,
            pages,
            reason: apply.reason.to_string(),
        })
    }

    /// Mark one instance unreachable. Membership stays visible but stale.
    pub fn mark_offline(&self, instance: &str) -> HubResult<()> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.registry.mark_offline(&binding.authority, instance)
    }

    /// Admit or resume an eligible Cloud device without pairing.
    pub fn admit_cloud_device(
        &self,
        device: &DeviceId,
        key: PublicKeyRef,
        rights: Rights,
    ) -> HubResult<Grant> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.grants.admit_cloud(&binding, device, key, rights)
    }

    /// Admit a Cloud device proved by an Access-authorized pairing claim.
    pub fn admit_cloud_paired(
        &self,
        device: &DeviceId,
        public_key: &[u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN],
    ) -> HubResult<Grant> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.admit_cloud(
            &binding,
            device,
            PublicKeyRef::from_public_key(public_key),
            Rights::FULL,
        )?;
        self.store.upsert_transport_peer(
            binding.authority.as_str(),
            device.as_str(),
            public_key,
            &grant.grant_id,
            now_unix_ms(),
        )?;
        Ok(grant)
    }

    /// Admit a device proved by a pairing claim. Access has already consumed
    /// the invitation; this Host owns the resulting grant.
    pub fn admit_paired_device(
        &self,
        device: &DeviceId,
        public_key: &[u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN],
    ) -> HubResult<Grant> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.admit_paired(
            &binding,
            device,
            PublicKeyRef::from_public_key(public_key),
            Rights::FULL,
        )?;
        self.store.upsert_transport_peer(
            binding.authority.as_str(),
            device.as_str(),
            public_key,
            &grant.grant_id,
            now_unix_ms(),
        )?;
        Ok(grant)
    }

    /// Read native pending approvals and assign stable public aliases even
    /// when no device is watching the session.
    pub async fn approvals(
        &self,
        device: &DeviceId,
        session: Option<&PublicSessionId>,
    ) -> HubResult<Vec<RoutedApproval>> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Approve)
            && !grant.rights.allows(crate::types::Right::Read)
        {
            return Err(HubError::RightDenied);
        }
        let authority = binding.authority.as_str();
        let scoped = session
            .map(|id| {
                self.store
                    .session_by_public(authority, id.as_str())?
                    .ok_or(HubError::SessionNotFound)
            })
            .transpose()?;
        let instances = if let Some(scoped) = &scoped {
            let instance = self.instance_for_session(&binding.authority, scoped)?;
            if scoped.stale
                || scoped.incarnation != instance.incarnation
                || !self.inventory.is_visible(authority, &instance, scoped)?
            {
                return Err(HubError::ScopeDenied);
            }
            vec![instance]
        } else {
            self.store.instances(authority)?
        };
        let native = scoped
            .as_ref()
            .map(|row| NativeSessionId(row.native_id.clone()));
        let deadline = tokio::time::Instant::now() + self.isolation.deadline(0);
        let mut approvals = BTreeMap::new();
        for instance in instances {
            if !instance.checked || !instance.capabilities.contains(&OperationKind::Approve) {
                continue;
            }
            let connection = match self.registry.fence(
                &binding.authority,
                &instance.public_id,
                &instance.incarnation,
                instance.visibility_generation,
            ) {
                Ok(attached) => attached.connection.clone(),
                Err(HubError::Offline | HubError::AgentConflict) if scoped.is_none() => continue,
                Err(error) => return Err(error),
            };
            let _permit = self.isolation.try_begin_operation(&instance.public_id)?;
            let pending = tokio::time::timeout_at(deadline, connection.approvals(native.as_ref()))
                .await
                .map_err(|_| HubError::Offline)?
                .map_err(|error| {
                    HubError::Adapter(format!("approval list failed ({})", error_kind(&error)))
                })?;
            if self.authority.require()? != binding
                || self.grants.authenticate(&binding, device)?.grant_id != grant.grant_id
                || !self.registry.is_publishable(
                    authority,
                    &instance.public_id,
                    &instance.incarnation,
                    instance.visibility_generation,
                )
            {
                return Err(HubError::StaleTarget);
            }
            for request in pending {
                if native.as_ref().is_some_and(|id| id != &request.session)
                    || request.expires_at_unix_ms <= now_unix_ms()
                {
                    continue;
                }
                let Some(row) = self.store.session_by_native(
                    authority,
                    &instance.registration,
                    &request.session.0,
                )?
                else {
                    continue;
                };
                if row.stale
                    || row.incarnation != instance.incarnation
                    || !self.inventory.is_visible(authority, &instance, &row)?
                {
                    continue;
                }
                let alias = self.store.alias_approval(
                    authority,
                    &instance.registration,
                    &instance.incarnation,
                    &row.public_id,
                    &request,
                )?;
                if alias.decision.is_none() {
                    let approval = routed_approval(alias, instance.public_id.clone())?;
                    approvals.insert(approval.approval_id.clone(), approval);
                }
            }
        }
        let mut rows: Vec<_> = approvals.into_values().collect();
        rows.sort_by_key(|approval| approval.expires_at_unix_ms);
        Ok(rows)
    }

    /// One pending approval by public id.
    pub fn approval(
        &self,
        device: &DeviceId,
        approval_id: &PublicApprovalId,
    ) -> HubResult<RoutedApproval> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Approve)
            && !grant.rights.allows(crate::types::Right::Read)
        {
            return Err(HubError::RightDenied);
        }
        let row = self
            .store
            .approval_by_public(binding.authority.as_str(), approval_id.as_str())?
            .filter(|row| row.active && !row.retired)
            .ok_or(HubError::ApprovalNotFound)?;
        let instance = self
            .store
            .instances(binding.authority.as_str())?
            .into_iter()
            .find(|instance| instance.registration == row.registration)
            .map(|instance| instance.public_id)
            .unwrap_or_default();
        routed_approval(row, instance)
    }

    /// Durable journal row for one command issued by this device grant.
    pub fn command_result(
        &self,
        device: &DeviceId,
        command_id: &str,
    ) -> HubResult<Option<crate::store::JournalRow>> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Read) {
            return Err(HubError::RightDenied);
        }
        Ok(self
            .store
            .journal_entry(binding.authority.as_str(), &grant.grant_id, command_id)?)
    }

    /// Pending question facts for one device, optionally scoped to a session.
    pub fn questions(
        &self,
        device: &DeviceId,
        session: Option<&PublicSessionId>,
    ) -> HubResult<Vec<RoutedQuestion>> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Approve)
            && !grant.rights.allows(crate::types::Right::Read)
        {
            return Err(HubError::RightDenied);
        }
        let instances = self.store.instances(binding.authority.as_str())?;
        let rows = self.store.questions_for_session(
            binding.authority.as_str(),
            session.map(PublicSessionId::as_str),
        )?;
        rows.into_iter()
            .map(|row| {
                let instance = instances
                    .iter()
                    .find(|instance| instance.registration == row.registration)
                    .map(|instance| instance.public_id.clone())
                    .unwrap_or_default();
                routed_question(row, instance)
            })
            .collect()
    }

    /// One pending question by public id.
    pub fn question(
        &self,
        device: &DeviceId,
        question_id: &PublicQuestionId,
    ) -> HubResult<RoutedQuestion> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Approve)
            && !grant.rights.allows(crate::types::Right::Read)
        {
            return Err(HubError::RightDenied);
        }
        let row = self
            .store
            .question_by_public(binding.authority.as_str(), question_id.as_str())?
            .filter(|row| row.active && !row.retired)
            .ok_or(HubError::QuestionNotFound)?;
        let instance = self
            .store
            .instances(binding.authority.as_str())?
            .into_iter()
            .find(|instance| instance.registration == row.registration)
            .map(|instance| instance.public_id)
            .unwrap_or_default();
        routed_question(row, instance)
    }

    /// Create a Standalone invitation for one explicit pairing.
    pub fn create_pairing_invitation(
        &self,
        rights: Rights,
        ttl: Duration,
    ) -> HubResult<PairingInvitation> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.grants.create_invitation(&binding, rights, ttl)
    }

    /// Cancel an unredeemed Standalone invitation so it can no longer be redeemed.
    pub fn cancel_pairing_invitation(&self, invitation_id: &str) -> HubResult<bool> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.grants.cancel_invitation(&binding, invitation_id)
    }

    /// Redeem a Standalone invitation.
    pub fn redeem_pairing_invitation(
        &self,
        invitation_id: &str,
        secret: &str,
        device: &DeviceId,
        key: PublicKeyRef,
    ) -> HubResult<Grant> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.grants
            .redeem_invitation(&binding, invitation_id, secret, device, key)
    }

    /// Resume a stored grant after proving the device key.
    pub fn resume_grant(&self, device: &DeviceId, key: PublicKeyRef) -> HubResult<Grant> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.grants.resume(&binding, device, key)
    }

    /// Register the exact hybrid public key for an active device grant. The
    /// key must hash to the grant's stored reference; a mismatch fails closed.
    pub fn register_transport_peer(
        &self,
        device: &DeviceId,
        public_key: &[u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN],
        grant_id: &str,
    ) -> HubResult<()> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self
            .grants
            .find(&binding, device)?
            .ok_or(HubError::Unauthorized)?;
        if grant.grant_id != grant_id {
            return Err(HubError::Unauthorized);
        }
        if PublicKeyRef::from_public_key(public_key) != grant.public_key {
            return Err(HubError::RecoveryRequired);
        }
        self.store.upsert_transport_peer(
            binding.authority.as_str(),
            device.as_str(),
            public_key,
            grant_id,
            now_unix_ms(),
        )?;
        Ok(())
    }

    /// Resolve the hybrid key and grant bound to one device, if both are live.
    pub fn transport_peer(
        &self,
        device: &DeviceId,
    ) -> HubResult<Option<([u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN], String)>> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let Some((bytes, grant_id)) = self
            .store
            .transport_peer(binding.authority.as_str(), device.as_str())?
        else {
            return Ok(None);
        };
        let Some(grant) = self.grants.find(&binding, device)? else {
            return Ok(None);
        };
        if grant.revoked || grant.grant_id != grant_id {
            return Ok(None);
        }
        let key: [u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN] =
            bytes.try_into().map_err(|_| {
                HubError::InvalidRequest("stored transport key has the wrong length".into())
            })?;
        Ok(Some((key, grant_id)))
    }

    /// Revoke one device grant.
    pub fn revoke_grant(&self, grant_id: &str, reason: &str) -> HubResult<bool> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let revoked = self.grants.revoke(&binding, grant_id, reason)?;
        if revoked {
            self.notify_grant_revocation();
            self.open_answers.cancel_where(|key| key.grant == grant_id);
            if let Some(grant) = self
                .store
                .grant_by_id(binding.authority.as_str(), grant_id)?
            {
                self.store
                    .delete_transport_peer(binding.authority.as_str(), &grant.device_id)?;
            }
        }
        Ok(revoked)
    }

    /// Recover the original outcome of one operation, scoped to its device.
    pub fn recover(
        &self,
        device: &DeviceId,
        operation_id: &str,
    ) -> HubResult<Option<OperationReceipt>> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        if operation_id.is_empty() {
            return Err(HubError::InvalidRequest("operation id is empty".into()));
        }
        let row = self.store.recover_journal(
            binding.authority.as_str(),
            device.as_str(),
            operation_id,
        )?;
        Ok(row.as_ref().map(receipt_from_journal))
    }

    /// Route one operation through the full admission pipeline.
    pub async fn dispatch(
        &self,
        device: &DeviceId,
        operation: RoutedOperation,
    ) -> HubResult<OperationReceipt> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let authority = binding.authority.as_str().to_string();
        if operation.operation_id.trim().is_empty() {
            return Err(HubError::InvalidRequest("operation id is empty".into()));
        }
        if operation.protocol_version != self.config.protocol_version {
            return Ok(OperationReceipt {
                operation_id: operation.operation_id,
                state: ReceiptState::Denied,
                instance: None,
                session: None,
                detail: Some("protocol_mismatch".into()),
                result: None,
            });
        }
        let Some(grant) = self.grants.find(&binding, device)? else {
            return Err(HubError::Unauthorized);
        };
        let digest = operation_digest(&operation)?;
        if let Some(existing) =
            self.store
                .journal_entry(&authority, &grant.grant_id, &operation.operation_id)?
        {
            return duplicate_receipt(&operation, &existing, &digest);
        }
        if grant.revoked {
            return self.record_terminal(
                &authority,
                &grant,
                &operation,
                &digest,
                JournalState::Denied,
                Some(RejectCode::ScopeDenied),
                "grant_revoked",
                None,
                None,
                None,
            );
        }
        let Some(right) = operation.kind.required_right() else {
            return self.record_terminal(
                &authority,
                &grant,
                &operation,
                &digest,
                JournalState::Denied,
                None,
                "unclassified_operation",
                None,
                None,
                None,
            );
        };
        if !grant.rights.allows(right) {
            return self.record_terminal(
                &authority,
                &grant,
                &operation,
                &digest,
                JournalState::Denied,
                Some(RejectCode::ScopeDenied),
                "right_denied",
                None,
                None,
                None,
            );
        }
        if !payload_matches(&operation.kind, &operation.payload) {
            return Err(HubError::InvalidRequest(
                "payload does not match the operation kind".into(),
            ));
        }

        let resolved = match self.resolve_target(&authority, &grant, &operation) {
            Ok(resolved) => resolved,
            Err(error) => {
                return self.deny_error(
                    &authority, &grant, &operation, &digest, &error, None, None, None,
                )
            }
        };
        let instance = &resolved.instance;
        if operation.kind != OperationKind::ListInstances
            && operation.kind != OperationKind::ReadMessageReply
            && !instance.capabilities.contains(&operation.kind)
        {
            return self.record_terminal(
                &authority,
                &grant,
                &operation,
                &digest,
                JournalState::Rejected,
                Some(RejectCode::Unsupported),
                "capability_missing",
                Some(&instance.public_id),
                resolved
                    .session
                    .as_ref()
                    .map(|session| session.public_id.as_str()),
                Some(&instance.incarnation),
            );
        }
        if let Err(error) = self.check_session(&binding, &resolved, &operation.kind) {
            return self.deny_error(
                &authority,
                &grant,
                &operation,
                &digest,
                &error,
                Some(&instance.public_id),
                resolved
                    .session
                    .as_ref()
                    .map(|session| session.public_id.as_str()),
                Some(&instance.incarnation),
            );
        }
        if let Some(attachment) = &resolved.attachment {
            if attachment.grant_id != grant.grant_id {
                return self.deny_error(
                    &authority,
                    &grant,
                    &operation,
                    &digest,
                    &HubError::ScopeDenied,
                    Some(&instance.public_id),
                    resolved
                        .session
                        .as_ref()
                        .map(|session| session.public_id.as_str()),
                    Some(&instance.incarnation),
                );
            }
            if matches!(operation.kind, OperationKind::AttachmentPull)
                && (!attachment.open
                    || attachment.generation != instance.visibility_generation
                    || attachment.incarnation != instance.incarnation)
            {
                return self.deny_error(
                    &authority,
                    &grant,
                    &operation,
                    &digest,
                    &HubError::StaleTarget,
                    Some(&instance.public_id),
                    resolved
                        .session
                        .as_ref()
                        .map(|session| session.public_id.as_str()),
                    Some(&instance.incarnation),
                );
            }
        }
        let uses_question_alias = match &operation.payload {
            OperationPayload::Question { .. } => true,
            OperationPayload::BatchQuestion(answer) => self
                .store
                .question_by_public(&authority, answer.batch_id.as_str())?
                .is_some(),
            _ => false,
        };
        match operation.kind {
            OperationKind::Approve => {
                return self
                    .dispatch_approval(&binding, &grant, &operation, &digest, &resolved)
                    .await
            }
            OperationKind::AnswerQuestion if uses_question_alias => {
                return self
                    .dispatch_answer(&binding, &grant, &operation, &digest, &resolved)
                    .await
            }
            OperationKind::Watch => {
                return self.record_terminal(
                    &authority,
                    &grant,
                    &operation,
                    &digest,
                    JournalState::Rejected,
                    Some(RejectCode::Unsupported),
                    "use_watch_endpoint",
                    Some(&instance.public_id),
                    resolved
                        .session
                        .as_ref()
                        .map(|session| session.public_id.as_str()),
                    Some(&instance.incarnation),
                )
            }
            _ => {}
        }

        // Durable admission, then the exact incarnation fence immediately
        // before the native call.
        let permit = self.isolation.try_begin_operation(&instance.public_id)?;
        let entry = NewJournal {
            grant_id: &grant.grant_id,
            operation_id: &operation.operation_id,
            digest: &digest,
            kind: operation.kind.wire_code(),
            instance_public: Some(&instance.public_id),
            public_session: resolved
                .session
                .as_ref()
                .map(|session| session.public_id.as_str()),
            incarnation: Some(&instance.incarnation),
        };
        let admission = self.store.admit_journal(&authority, &entry)?;
        let row = match admission {
            Admission::Inserted => None,
            Admission::Existing(row) => Some(row),
            Admission::DecisionTaken => None,
        };
        if let Some(row) = row {
            return duplicate_receipt(&operation, &row, &digest);
        }
        let session_public = resolved
            .session
            .as_ref()
            .and_then(|session| PublicSessionId::from_hex(&session.public_id).ok());
        let instance_public = instance.public_id.clone();
        let generation = instance.visibility_generation;
        let incarnation = instance.incarnation.clone();
        let attached = match self.registry.fence(
            &binding.authority,
            &instance_public,
            &incarnation,
            generation,
        ) {
            Ok(attached) => attached,
            Err(error) => {
                self.finish(
                    &authority,
                    &grant,
                    &operation,
                    JournalState::FailedBeforeDispatch,
                    Some(RejectCode::StaleTarget),
                    Some("target_changed_before_dispatch"),
                    None,
                )?;
                return Ok(OperationReceipt {
                    operation_id: operation.operation_id,
                    state: ReceiptState::FailedBeforeDispatch,
                    instance: Some(instance_public),
                    session: session_public,
                    detail: Some(error.to_string()),
                    result: None,
                });
            }
        };
        let pending_interrupt_answers = match (&operation.kind, &session_public) {
            (OperationKind::Interrupt, Some(session)) => {
                self.open_answers.in_session(&authority, session)
            }
            _ => Vec::new(),
        };
        let deadline = self.isolation.deadline(operation.deadline_ms);
        let outcome = match (&operation.payload, resolved.session.as_ref()) {
            (OperationPayload::BatchQuestion(answer), Some(session)) => {
                let call = self.answer_batch(
                    &binding,
                    device,
                    &grant,
                    &resolved.instance,
                    session,
                    &attached,
                    &operation.operation_id,
                    answer,
                );
                tokio::time::timeout(deadline, call)
                    .await
                    .unwrap_or_else(|_| NativeCallOutcome::Unknown("deadline exceeded".into()))
            }
            (OperationPayload::CancelBatchQuestion(cancel), Some(session)) => {
                let call = self.cancel_batch(
                    &binding,
                    device,
                    &grant,
                    &resolved.instance,
                    session,
                    &attached,
                    cancel,
                );
                tokio::time::timeout(deadline, call)
                    .await
                    .unwrap_or_else(|_| NativeCallOutcome::Unknown("deadline exceeded".into()))
            }
            _ => {
                let invoke = self.invoke(&authority, &operation, &resolved, &attached, deadline);
                if matches!(
                    &operation.kind,
                    OperationKind::QueueEdit
                        | OperationKind::QueueRemove
                        | OperationKind::QueuePromote
                ) {
                    self.with_queue_grant(&authority, &grant, invoke).await
                } else {
                    invoke.await
                }
            }
        };
        if !pending_interrupt_answers.is_empty() && outcome.state() == JournalState::Confirmed {
            self.open_answers.cancel_snapshot(pending_interrupt_answers);
        }
        drop(permit);
        let receipt = self.finish_native(
            &authority,
            &grant,
            &operation,
            outcome,
            Some(instance_public),
            session_public,
        )?;
        Ok(receipt)
    }

    pub(crate) fn notify_grant_revocation(&self) {
        self.grant_revocations.send_replace(());
    }

    async fn with_queue_grant(
        &self,
        authority: &str,
        grant: &Grant,
        operation: impl std::future::Future<Output = NativeCallOutcome>,
    ) -> NativeCallOutcome {
        let active = || {
            self.store
                .grant_by_id(authority, &grant.grant_id)
                .is_ok_and(|row| row.is_some_and(|row| row.revoked_at.is_none()))
        };
        // Subscribe before reading the grant so a revocation between setup
        // and the first poll still takes priority over the adapter future.
        let mut changes = self.grant_revocations.subscribe();
        let revoked = async { while active() && changes.changed().await.is_ok() {} };
        let outcome = tokio::select! {
            biased;
            _ = revoked => None,
            outcome = operation => Some(outcome),
        };
        match outcome {
            Some(outcome) if active() => outcome,
            // Dropping the adapter future stops a pending preflight. If the
            // mutation already crossed the source boundary it cannot be undone.
            _ => NativeCallOutcome::Unknown("grant revoked during queue mutation".into()),
        }
    }

    /// Test-only: drop live adapter handles without touching stored instance
    /// availability or session staleness, so a test can simulate an agent
    /// process that vanished between heartbeats.
    #[cfg(test)]
    pub(crate) fn forget_live_instances_for_test(&self) {
        self.registry.clear_live();
    }

    /// Close the Hub: stop publication, mark instances offline and release the
    /// single-writer lock. Already committed journal rows remain recoverable.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.open_answers.cancel_where(|_| true);
        self.registry.clear_live();
        if let Some(binding) = self.authority.current() {
            let _ = self.registry.mark_all_offline(&binding.authority);
        }
        let guard = self
            .state_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.release();
    }

    /// Whether [`Hub::close`] already ran. Readiness uses this as its local
    /// store/state probe without opening a second SQLite connection.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn ensure_open(&self) -> HubResult<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(HubError::Closed);
        }
        Ok(())
    }

    fn resolve_target(
        &self,
        authority: &str,
        grant: &Grant,
        operation: &RoutedOperation,
    ) -> HubResult<ResolvedTarget> {
        let attachment = match &operation.payload {
            OperationPayload::AttachmentPull { handle, .. }
            | OperationPayload::AttachmentClose { handle, .. } => {
                Some(self.store.attachment(authority, handle)?.ok_or_else(|| {
                    HubError::InvalidRequest("attachment handle is not known".into())
                })?)
            }
            _ => None,
        };
        if let Some(attachment) = &attachment {
            if attachment.grant_id != grant.grant_id {
                return Err(HubError::ScopeDenied);
            }
            if let OperationTarget::Session(requested) = &operation.target {
                if requested.as_str() != attachment.public_session {
                    return Err(HubError::ScopeDenied);
                }
            }
            let session = self
                .store
                .session_by_public(authority, &attachment.public_session)?
                .ok_or(HubError::SessionNotFound)?;
            let instance = self
                .store
                .instance_by_public(authority, &session.agent_id)?
                .ok_or(HubError::InstanceNotFound)?;
            if !instance.checked {
                return Err(HubError::NotChecked);
            }
            return Ok(ResolvedTarget {
                instance,
                session: Some(session),
                attachment: Some(attachment.clone()),
            });
        }

        let approval_alias = match &operation.payload {
            OperationPayload::Approval { public_id, .. } => Some(
                self.store
                    .approval_by_public(authority, public_id.as_str())?
                    .ok_or(HubError::ApprovalNotFound)?,
            ),
            _ => None,
        };
        if let Some(alias) = approval_alias {
            let session = self
                .store
                .session_by_public(authority, &alias.public_session)?
                .ok_or(HubError::SessionNotFound)?;
            let instance = self
                .store
                .instances(authority)?
                .into_iter()
                .find(|row| row.registration == alias.registration)
                .ok_or(HubError::InstanceNotFound)?;
            if !instance.checked {
                return Err(HubError::NotChecked);
            }
            return Ok(ResolvedTarget {
                instance,
                session: Some(session),
                attachment: None,
            });
        }
        let question_alias = match &operation.payload {
            OperationPayload::Question { public_id, .. } => Some(
                self.store
                    .question_by_public(authority, public_id.as_str())?
                    .ok_or(HubError::QuestionNotFound)?,
            ),
            _ => None,
        };
        if let Some(alias) = question_alias {
            let session = self
                .store
                .session_by_public(authority, &alias.public_session)?
                .ok_or(HubError::SessionNotFound)?;
            let instance = self
                .store
                .instances(authority)?
                .into_iter()
                .find(|row| row.registration == alias.registration)
                .ok_or(HubError::InstanceNotFound)?;
            if !instance.checked {
                return Err(HubError::NotChecked);
            }
            return Ok(ResolvedTarget {
                instance,
                session: Some(session),
                attachment: None,
            });
        }
        let (instance, session) = match &operation.target {
            OperationTarget::Instance(public_id) => {
                if public_id.is_empty() {
                    return Err(HubError::InvalidRequest("agent_id is required".into()));
                }
                let instance = self
                    .store
                    .instance_by_public(authority, public_id)?
                    .ok_or(HubError::InstanceNotFound)?;
                // The wire prefers a public ID. Resolve it before dispatch so
                // an adapter never receives an arbitrary native ID from a client.
                let session = match &operation.payload {
                    OperationPayload::Create {
                        preferred_session: Some(preferred),
                        ..
                    } => Some(
                        self.store
                            .session_by_public(authority, preferred.as_str())?
                            .ok_or(HubError::SessionNotFound)?,
                    ),
                    _ => None,
                };
                (instance, session)
            }
            OperationTarget::Auto => {
                return Err(HubError::InvalidRequest(
                    "agent_id is required for this operation".into(),
                ))
            }
            OperationTarget::Session(public_session) => {
                let session = self
                    .store
                    .session_by_public(authority, public_session.as_str())?
                    .ok_or(HubError::SessionNotFound)?;
                let instance = self
                    .store
                    .instance_by_public(authority, &session.agent_id)?
                    .ok_or(HubError::InstanceNotFound)?;
                (instance, Some(session))
            }
        };
        if !instance.checked {
            return Err(HubError::NotChecked);
        }
        if instance.availability == Availability::Conflict {
            return Err(HubError::AgentConflict);
        }
        if matches!(
            operation.kind,
            OperationKind::CreateSession | OperationKind::ListModels
        ) && matches!(
            instance.availability,
            Availability::Offline | Availability::IdentityUnstable
        ) {
            return Err(HubError::Offline);
        }
        Ok(ResolvedTarget {
            instance,
            session,
            attachment: None,
        })
    }

    fn check_session(
        &self,
        _binding: &AuthorityBinding,
        resolved: &ResolvedTarget,
        kind: &OperationKind,
    ) -> HubResult<()> {
        if matches!(
            kind,
            OperationKind::ListInstances | OperationKind::ListSessions | OperationKind::ListModels
        ) || (*kind == OperationKind::CreateSession && resolved.session.is_none())
        {
            return Ok(());
        }
        let session = resolved.session.as_ref().ok_or_else(|| {
            HubError::InvalidRequest("operation requires a session target".into())
        })?;
        if !session.active || session.incarnation != resolved.instance.incarnation {
            return Err(HubError::StaleTarget);
        }
        let authority = _binding.authority.as_str();
        if !self
            .inventory
            .is_visible(authority, &resolved.instance, session)?
        {
            return Err(HubError::ScopeDenied);
        }
        if (is_mutating(kind) || *kind == OperationKind::CreateSession) && !session.verified_target
        {
            return Err(HubError::ScopeDenied);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn deny_error(
        &self,
        authority: &str,
        grant: &Grant,
        operation: &RoutedOperation,
        digest: &str,
        error: &HubError,
        instance: Option<&str>,
        session: Option<&str>,
        incarnation: Option<&str>,
    ) -> HubResult<OperationReceipt> {
        let (state, code, detail) = denial_for(error);
        // Approval refusals have four dedicated wire codes. The generic
        // journal detail names the mechanism; map the kind-specific ones here
        // so a client can refresh instead of treating them as internal faults.
        let detail = match (&operation.kind, error) {
            (crate::types::OperationKind::Approve, HubError::Expired) => "approval_expired",
            (crate::types::OperationKind::Approve, HubError::AlreadyDecided) => {
                "approval_already_resolved"
            }
            _ => detail,
        };
        self.record_terminal(
            authority,
            grant,
            operation,
            digest,
            state,
            code,
            detail,
            instance,
            session,
            incarnation,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_terminal(
        &self,
        authority: &str,
        grant: &Grant,
        operation: &RoutedOperation,
        digest: &str,
        state: JournalState,
        code: Option<RejectCode>,
        detail: &str,
        instance: Option<&str>,
        session: Option<&str>,
        incarnation: Option<&str>,
    ) -> HubResult<OperationReceipt> {
        let entry = NewJournal {
            grant_id: &grant.grant_id,
            operation_id: &operation.operation_id,
            digest,
            kind: operation.kind.wire_code(),
            instance_public: instance,
            public_session: session,
            incarnation,
        };
        let code = code.map(RejectCode::wire_code);
        match self
            .store
            .record_journal(authority, &entry, state, code, Some(detail))?
        {
            Admission::Inserted | Admission::DecisionTaken => Ok(OperationReceipt {
                operation_id: operation.operation_id.clone(),
                state: receipt_state(state),
                instance: instance.map(str::to_string),
                session: session.and_then(|value| PublicSessionId::from_hex(value).ok()),
                detail: Some(detail.to_string()),
                result: None,
            }),
            Admission::Existing(row) => duplicate_receipt(operation, &row, digest),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        authority: &str,
        grant: &Grant,
        operation: &RoutedOperation,
        state: JournalState,
        code: Option<RejectCode>,
        detail: Option<&str>,
        result: Option<&serde_json::Value>,
    ) -> HubResult<()> {
        let result = match result {
            Some(value) => Some(
                serde_json::to_string(value)
                    .map_err(|error| HubError::InvalidRequest(error.to_string()))?,
            ),
            None => None,
        };
        self.store.finish_journal(
            authority,
            &grant.grant_id,
            &operation.operation_id,
            state,
            code.map(RejectCode::wire_code),
            detail,
            result.as_deref(),
        )?;
        Ok(())
    }

    async fn dispatch_approval(
        &self,
        binding: &AuthorityBinding,
        grant: &Grant,
        operation: &RoutedOperation,
        digest: &str,
        resolved: &ResolvedTarget,
    ) -> HubResult<OperationReceipt> {
        let authority = binding.authority.as_str();
        let (public_id, decision, supplied_digest, supplied_version) = match &operation.payload {
            OperationPayload::Approval {
                public_id,
                decision,
                digest_hex,
                version,
            } => (public_id, decision, digest_hex, *version),
            _ => {
                return Err(HubError::InvalidRequest(
                    "approval payload is missing".into(),
                ))
            }
        };
        let session = resolved.session.as_ref().ok_or(HubError::SessionNotFound)?;
        let alias = match self
            .store
            .approval_by_public(authority, public_id.as_str())?
        {
            Some(alias) => alias,
            None => {
                return self.deny_error(
                    authority,
                    grant,
                    operation,
                    digest,
                    &HubError::ApprovalNotFound,
                    Some(&resolved.instance.public_id),
                    Some(&session.public_id),
                    Some(&resolved.instance.incarnation),
                )
            }
        };
        if alias.registration != resolved.instance.registration
            || alias.incarnation != resolved.instance.incarnation
            || alias.public_session != session.public_id
            || alias.retired
            || !alias.active
        {
            return self.deny_error(
                authority,
                grant,
                operation,
                digest,
                &HubError::ApprovalNotFound,
                Some(&resolved.instance.public_id),
                Some(&session.public_id),
                Some(&resolved.instance.incarnation),
            );
        }
        if alias.decision.is_some() {
            return self.deny_error(
                authority,
                grant,
                operation,
                digest,
                &HubError::AlreadyDecided,
                Some(&resolved.instance.public_id),
                Some(&session.public_id),
                Some(&resolved.instance.incarnation),
            );
        }
        let expires_at = alias.expires_at_unix_ms;
        if expires_at <= now_unix_ms() {
            return self.deny_error(
                authority,
                grant,
                operation,
                digest,
                &HubError::Expired,
                Some(&resolved.instance.public_id),
                Some(&session.public_id),
                Some(&resolved.instance.incarnation),
            );
        }
        let expected = approval_row_digest(&alias);
        if supplied_version != alias.version
            || !bool::from(expected.as_bytes().ct_eq(supplied_digest.as_bytes()))
        {
            return self.deny_error(
                authority,
                grant,
                operation,
                digest,
                &HubError::ApprovalGuardMismatch,
                Some(&resolved.instance.public_id),
                Some(&session.public_id),
                Some(&resolved.instance.incarnation),
            );
        }
        let permit = self
            .isolation
            .try_begin_operation(&resolved.instance.public_id)?;
        let entry = NewJournal {
            grant_id: &grant.grant_id,
            operation_id: &operation.operation_id,
            digest,
            kind: operation.kind.wire_code(),
            instance_public: Some(&resolved.instance.public_id),
            public_session: Some(&session.public_id),
            incarnation: Some(&resolved.instance.incarnation),
        };
        let decision_key = match decision {
            Decision::Approve => "approve",
            Decision::Reject => "reject",
        };
        let admission = self.store.admit_approval(
            authority,
            &entry,
            public_id.as_str(),
            decision_key,
            now_unix_ms(),
        )?;
        let refusal = match admission {
            ApprovalAdmission::Inserted => None,
            ApprovalAdmission::Existing(row) => return duplicate_receipt(operation, &row, digest),
            ApprovalAdmission::AlreadyResolved => Some("approval_already_resolved"),
            ApprovalAdmission::Expired => Some("approval_expired"),
            ApprovalAdmission::Unavailable => Some("approval_unavailable"),
        };
        if let Some(detail) = refusal {
            return Ok(OperationReceipt {
                operation_id: operation.operation_id.clone(),
                state: ReceiptState::Denied,
                instance: Some(resolved.instance.public_id.clone()),
                session: Some(PublicSessionId::from_hex(&session.public_id)?),
                detail: Some(detail.into()),
                result: None,
            });
        }
        let attached = match self.registry.fence(
            &binding.authority,
            &resolved.instance.public_id,
            &resolved.instance.incarnation,
            resolved.instance.visibility_generation,
        ) {
            Ok(attached) => attached,
            Err(error) => {
                self.store.release_approval(authority, public_id.as_str())?;
                self.finish(
                    authority,
                    grant,
                    operation,
                    JournalState::FailedBeforeDispatch,
                    Some(RejectCode::StaleTarget),
                    Some("target_changed_before_dispatch"),
                    None,
                )?;
                drop(permit);
                return Ok(OperationReceipt {
                    operation_id: operation.operation_id.clone(),
                    state: ReceiptState::FailedBeforeDispatch,
                    instance: Some(resolved.instance.public_id.clone()),
                    session: Some(PublicSessionId::from_hex(&session.public_id)?),
                    detail: Some(error.to_string()),
                    result: None,
                });
            }
        };
        let request = ApprovalRequest {
            native_id: alias.native_id.clone(),
            session: NativeSessionId(alias.native_session.clone()),
            turn: alias.native_turn.clone().map(NativeTurnId),
            tool_name: alias.tool_name.clone(),
            call_id: alias.call_id.clone(),
            reason: alias.reason.clone(),
            version: alias.version,
            expires_at_unix_ms: alias.expires_at_unix_ms,
            native_guard: alias.native_guard.clone(),
        };
        let deadline = self.isolation.deadline(operation.deadline_ms);
        let call = attached
            .connection
            .resolve_approval(&request, decision.clone());
        let outcome = match tokio::time::timeout(deadline, call).await {
            Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
            Ok(Ok(outcome)) => NativeCallOutcome::from(outcome),
            Ok(Err(error)) => NativeCallOutcome::from_error(error),
        };
        let state = outcome.state();
        let code = outcome.code();
        let detail = outcome.detail();
        let result = outcome.result();
        drop(permit);
        self.store
            .complete_approval(authority, public_id.as_str(), state_label(state))?;
        self.finish(
            authority,
            grant,
            operation,
            state,
            code,
            Some(&detail),
            result.as_ref(),
        )?;
        Ok(OperationReceipt {
            operation_id: operation.operation_id.clone(),
            state: receipt_state(state),
            instance: Some(resolved.instance.public_id.clone()),
            session: Some(PublicSessionId::from_hex(&session.public_id)?),
            detail: Some(detail),
            result,
        })
    }

    async fn dispatch_answer(
        &self,
        binding: &AuthorityBinding,
        grant: &Grant,
        operation: &RoutedOperation,
        digest: &str,
        resolved: &ResolvedTarget,
    ) -> HubResult<OperationReceipt> {
        let authority = binding.authority.as_str();
        let (public_id, answer) = match &operation.payload {
            OperationPayload::Question { public_id, answer } => (public_id, answer.clone()),
            OperationPayload::BatchQuestion(batch) => {
                let [item] = batch.answers.as_slice() else {
                    return Err(HubError::InvalidRequest(
                        "a single-item source requires one answer".into(),
                    ));
                };
                if item.id != batch.batch_id.as_str() {
                    return Err(HubError::InvalidRequest(
                        "answer belongs to another question".into(),
                    ));
                }
                (
                    &batch.batch_id,
                    QuestionAnswer {
                        selected: item.selected.clone(),
                        free_text: item.custom.clone(),
                    },
                )
            }
            _ => {
                return Err(HubError::InvalidRequest(
                    "question payload is missing".into(),
                ))
            }
        };
        let session = resolved.session.as_ref().ok_or(HubError::SessionNotFound)?;
        let alias = match self
            .store
            .question_by_public(authority, public_id.as_str())?
        {
            Some(alias) => alias,
            None => {
                return self.deny_error(
                    authority,
                    grant,
                    operation,
                    digest,
                    &HubError::QuestionNotFound,
                    Some(&resolved.instance.public_id),
                    Some(&session.public_id),
                    Some(&resolved.instance.incarnation),
                )
            }
        };
        if alias.registration != resolved.instance.registration
            || alias.incarnation != resolved.instance.incarnation
            || alias.public_session != session.public_id
            || alias.retired
            || !alias.active
        {
            return self.deny_error(
                authority,
                grant,
                operation,
                digest,
                &HubError::QuestionNotFound,
                Some(&resolved.instance.public_id),
                Some(&session.public_id),
                Some(&resolved.instance.incarnation),
            );
        }
        if let OperationPayload::BatchQuestion(batch) = &operation.payload {
            let expected = question_digest(&alias.public_id, alias.version);
            if batch.source_epoch != format!("questions:{}", session.public_id)
                || batch.version != alias.version as u64
                || batch.phase != crate::question::NativeQuestionPhase::Open
                || !bool::from(
                    expected
                        .as_bytes()
                        .ct_eq(hex::encode(&batch.digest).as_bytes()),
                )
            {
                return self.record_terminal(
                    authority,
                    grant,
                    operation,
                    digest,
                    JournalState::Rejected,
                    Some(RejectCode::Conflict),
                    "conflict",
                    Some(&resolved.instance.public_id),
                    Some(&session.public_id),
                    Some(&resolved.instance.incarnation),
                );
            }
        }
        if alias.answered {
            return self.deny_error(
                authority,
                grant,
                operation,
                digest,
                &HubError::AlreadyDecided,
                Some(&resolved.instance.public_id),
                Some(&session.public_id),
                Some(&resolved.instance.incarnation),
            );
        }
        if alias.expires_at_unix_ms <= now_unix_ms() {
            return self.deny_error(
                authority,
                grant,
                operation,
                digest,
                &HubError::Expired,
                Some(&resolved.instance.public_id),
                Some(&session.public_id),
                Some(&resolved.instance.incarnation),
            );
        }
        let answer = normalize_answer(&alias.options, &answer);
        if !valid_answer(
            &alias.options,
            alias.allows_free_text,
            alias.answers,
            &answer,
        ) {
            return Err(HubError::InvalidRequest(
                "answer does not fit the question options".into(),
            ));
        }
        let permit = self
            .isolation
            .try_begin_operation(&resolved.instance.public_id)?;
        let entry = NewJournal {
            grant_id: &grant.grant_id,
            operation_id: &operation.operation_id,
            digest,
            kind: operation.kind.wire_code(),
            instance_public: Some(&resolved.instance.public_id),
            public_session: Some(&session.public_id),
            incarnation: Some(&resolved.instance.incarnation),
        };
        let admission =
            self.store
                .admit_answer(authority, &entry, public_id.as_str(), now_unix_ms())?;
        match admission {
            Admission::Inserted => {}
            Admission::Existing(row) => return duplicate_receipt(operation, &row, digest),
            Admission::DecisionTaken => {
                return Ok(OperationReceipt {
                    operation_id: operation.operation_id.clone(),
                    state: ReceiptState::Denied,
                    instance: Some(resolved.instance.public_id.clone()),
                    session: Some(PublicSessionId::from_hex(&session.public_id)?),
                    detail: Some("already_answered".into()),
                    result: None,
                });
            }
        }
        let attached = match self.registry.fence(
            &binding.authority,
            &resolved.instance.public_id,
            &resolved.instance.incarnation,
            resolved.instance.visibility_generation,
        ) {
            Ok(attached) => attached,
            Err(error) => {
                self.store.release_question(authority, public_id.as_str())?;
                self.finish(
                    authority,
                    grant,
                    operation,
                    JournalState::FailedBeforeDispatch,
                    Some(RejectCode::StaleTarget),
                    Some("target_changed_before_dispatch"),
                    None,
                )?;
                drop(permit);
                return Ok(OperationReceipt {
                    operation_id: operation.operation_id.clone(),
                    state: ReceiptState::FailedBeforeDispatch,
                    instance: Some(resolved.instance.public_id.clone()),
                    session: Some(PublicSessionId::from_hex(&session.public_id)?),
                    detail: Some(error.to_string()),
                    result: None,
                });
            }
        };
        let request = QuestionRequest {
            native_id: alias.native_id.clone(),
            session: NativeSessionId(alias.native_session.clone()),
            turn: alias.native_turn.clone().map(NativeTurnId),
            prompt: alias.prompt.clone(),
            options: alias.options.clone(),
            allows_free_text: alias.allows_free_text,
            answers: alias.answers,
            version: alias.version,
            expires_at_unix_ms: alias.expires_at_unix_ms,
            native_guard: alias.native_guard.clone(),
        };
        let deadline = self.isolation.deadline(operation.deadline_ms);
        let call = attached.connection.answer_question(&request, answer);
        let outcome = match tokio::time::timeout(deadline, call).await {
            Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
            Ok(Ok(crate::ExecutionOutcome::Confirmed(_))) => {
                question::question_outcome(public_id, crate::question::QuestionAnswerPhase::Settled)
            }
            Ok(Ok(outcome)) => NativeCallOutcome::from(outcome),
            Ok(Err(error)) => NativeCallOutcome::from_error(error),
        };
        let state = outcome.state();
        let code = outcome.code();
        let detail = outcome.detail();
        let result = outcome.result();
        drop(permit);
        self.store
            .complete_question(authority, public_id.as_str(), state_label(state))?;
        self.finish(
            authority,
            grant,
            operation,
            state,
            code,
            Some(&detail),
            result.as_ref(),
        )?;
        Ok(OperationReceipt {
            operation_id: operation.operation_id.clone(),
            state: receipt_state(state),
            instance: Some(resolved.instance.public_id.clone()),
            session: Some(PublicSessionId::from_hex(&session.public_id)?),
            detail: Some(detail),
            result,
        })
    }

    async fn invoke(
        &self,
        authority: &str,
        operation: &RoutedOperation,
        resolved: &ResolvedTarget,
        attached: &AttachedInstance,
        deadline: Duration,
    ) -> NativeCallOutcome {
        if matches!(&operation.kind, OperationKind::ListInstances) {
            return match self.store.instances(authority) {
                Ok(rows) => {
                    let instances: Vec<serde_json::Value> = rows
                        .into_iter()
                        .filter(|row| row.checked)
                        .map(|row| {
                            serde_json::json!({
                                "instance_id": row.public_id,
                                "product_key": row.product_key,
                                "label": row.label,
                                "availability": row.availability,
                            })
                        })
                        .collect();
                    NativeCallOutcome::Value(
                        ReceiptState::Confirmed,
                        serde_json::json!({ "instances": instances }),
                    )
                }
                Err(error) => NativeCallOutcome::from_hub_error(&HubError::from(error)),
            };
        }
        if matches!(&operation.kind, OperationKind::ListSessions) {
            return match self
                .inventory
                .visible_sessions(authority, &resolved.instance)
            {
                Ok(rows) => {
                    let sessions: Vec<serde_json::Value> = rows
                        .into_iter()
                        .map(|row| {
                            serde_json::json!({
                                "session_id": row.public_id,
                                "title": row.title,
                                "updated_at_unix_ms": row.updated_at_unix_ms,
                                "stale": row.stale,
                                "verified_target": row.verified_target,
                            })
                        })
                        .collect();
                    NativeCallOutcome::Value(
                        ReceiptState::Confirmed,
                        serde_json::json!({ "sessions": sessions }),
                    )
                }
                Err(error) => NativeCallOutcome::from_hub_error(&error),
            };
        }
        if matches!(&operation.kind, OperationKind::CreateSession) {
            let (cwd, workspace, preset) = match &operation.payload {
                OperationPayload::Create {
                    cwd,
                    workspace,
                    preset,
                    ..
                } => (cwd.clone(), workspace.clone(), preset.clone()),
                _ => (None, None, None),
            };
            let request = crate::CreateRequest {
                request_id: operation.operation_id.clone(),
                preferred_session: resolved
                    .session
                    .as_ref()
                    .map(|session| NativeSessionId(session.native_id.clone())),
                cwd: cwd.clone(),
                workspace,
                preset,
            };
            let call = attached.connection.create_session(request);
            let created = match tokio::time::timeout(deadline, call).await {
                Err(_) => return NativeCallOutcome::Unknown("deadline exceeded".into()),
                Ok(Err(error)) => return NativeCallOutcome::from_error(error),
                Ok(Ok(created)) => created,
            };
            let store_scope = match &resolved.instance.store {
                StoreKind::Isolated => None,
                StoreKind::Shared { store_id, .. } => Some(store_id.clone()),
            };
            // A preferred ID may be ineligible in the source. Only preserve
            // its metadata when the adapter confirms that exact native ID.
            let reused = resolved
                .session
                .as_ref()
                .filter(|session| session.native_id == created.native_id.0);
            let summary = SessionSummary {
                native_id: created.native_id.clone(),
                title: if created.title.is_empty() {
                    reused.map_or_else(|| "New session".into(), |session| session.title.clone())
                } else {
                    created.title
                },
                cwd: reused.map_or(cwd, |session| session.cwd.clone()),
                updated_at_unix_ms: now_unix_ms(),
                scope: ScopeProof {
                    store_id: store_scope.clone(),
                    proved_membership: true,
                    evidence: "created on the selected instance".into(),
                },
                verified_target: true,
                running: false,
                queued_prompts: 0,
            };
            let generation = resolved.instance.visibility_generation;
            match self.store.upsert_created_session(
                authority,
                &resolved.instance.registration,
                generation,
                &resolved.instance.incarnation,
                &summary,
                None,
            ) {
                Ok(true) => {}
                Ok(false) => {
                    return NativeCallOutcome::Rejected(
                        RejectCode::StaleTarget,
                        "the instance changed before creation completed".into(),
                    )
                }
                Err(error) => return NativeCallOutcome::from_hub_error(&error.into()),
            }
            let public = match self.store.session_by_native(
                authority,
                &resolved.instance.registration,
                &created.native_id.0,
            ) {
                Ok(Some(row)) => row.public_id,
                _ => {
                    return NativeCallOutcome::Rejected(
                        RejectCode::Internal,
                        "created session was not registered".into(),
                    )
                }
            };
            return NativeCallOutcome::Value(
                ReceiptState::Confirmed,
                serde_json::json!({
                    "session_id": public,
                    "agent_id": resolved.instance.public_id,
                    "warning": created.warning,
                }),
            );
        }
        if matches!(&operation.kind, OperationKind::Fork) {
            let parent = match &resolved.session {
                Some(session) => session,
                None => {
                    return NativeCallOutcome::Rejected(
                        RejectCode::InvalidRequest,
                        "fork requires a parent session".into(),
                    )
                }
            };
            let command = match native_command(operation, parent) {
                Ok(command) => command,
                Err(error) => return NativeCallOutcome::from_hub_error(&error),
            };
            let call = attached.connection.execute(command);
            let outcome = match tokio::time::timeout(deadline, call).await {
                Err(_) => return NativeCallOutcome::Unknown("deadline exceeded".into()),
                Ok(Err(error)) => return NativeCallOutcome::from_error(error),
                Ok(Ok(outcome)) => outcome,
            };
            let (child, warning) = match outcome {
                crate::types::ExecutionOutcome::Confirmed(receipt) => {
                    (receipt.native_receipt, receipt.lifecycle_warning)
                }
                crate::types::ExecutionOutcome::Rejected { code, detail } => {
                    return NativeCallOutcome::Rejected(code, detail)
                }
                crate::types::ExecutionOutcome::Unknown { detail } => {
                    return NativeCallOutcome::Unknown(detail)
                }
            };
            if child == parent.native_id || child.is_empty() {
                return NativeCallOutcome::Unknown("source did not confirm a distinct fork".into());
            }
            let summary = SessionSummary {
                native_id: NativeSessionId(child),
                title: format!("{} (fork)", parent.title),
                cwd: parent.cwd.clone(),
                updated_at_unix_ms: now_unix_ms(),
                scope: ScopeProof {
                    store_id: parent.scope_store_id.clone(),
                    proved_membership: true,
                    evidence: "forked from the selected instance".into(),
                },
                verified_target: true,
                running: false,
                queued_prompts: 0,
            };
            let generation = resolved.instance.visibility_generation;
            match self.store.upsert_created_session(
                authority,
                &resolved.instance.registration,
                generation,
                &resolved.instance.incarnation,
                &summary,
                Some(&parent.public_id),
            ) {
                Ok(true) => {}
                Ok(false) => {
                    return NativeCallOutcome::Rejected(
                        RejectCode::StaleTarget,
                        "the instance changed before the fork completed".into(),
                    )
                }
                Err(error) => return NativeCallOutcome::from_hub_error(&error.into()),
            }
            let public = match self.store.session_by_native(
                authority,
                &resolved.instance.registration,
                &summary.native_id.0,
            ) {
                Ok(Some(row)) => row.public_id,
                _ => {
                    return NativeCallOutcome::Rejected(
                        RejectCode::Internal,
                        "forked session was not registered".into(),
                    )
                }
            };
            return NativeCallOutcome::Value(
                ReceiptState::Confirmed,
                serde_json::json!({
                    "session_id": public,
                    "parent_session_id": parent.public_id,
                    "instance_id": resolved.instance.public_id,
                    "warning": warning,
                }),
            );
        }
        if matches!(&operation.kind, OperationKind::ListModels) {
            let native = resolved
                .session
                .as_ref()
                .map(|session| NativeSessionId(session.native_id.clone()))
                .unwrap_or_else(|| NativeSessionId(String::new()));
            let call = attached.connection.models(&native);
            return match tokio::time::timeout(deadline, call).await {
                Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
                Ok(Ok(catalog)) => NativeCallOutcome::Value(
                    ReceiptState::Confirmed,
                    serde_json::to_value(catalog).unwrap_or(serde_json::Value::Null),
                ),
                Ok(Err(error)) => NativeCallOutcome::from_error(error),
            };
        }
        let session = match &resolved.session {
            Some(session) => session,
            None => {
                return NativeCallOutcome::Rejected(
                    RejectCode::InvalidRequest,
                    "operation requires a session".into(),
                )
            }
        };
        match &operation.kind {
            OperationKind::ReadHistory => {
                let (cursor, cut, limit, exact) = match &operation.payload {
                    OperationPayload::ReadHistory {
                        cursor,
                        cut,
                        limit,
                        exact,
                    } => (cursor.clone(), cut.clone(), *limit, exact.clone()),
                    _ => (None, None, 50, None),
                };
                let limit = limit.clamp(1, 200);
                let native = NativeSessionId(session.native_id.clone());
                if let Some(exact) = exact {
                    let call = attached.connection.read_history_exact(&native, &exact);
                    match tokio::time::timeout(deadline, call).await {
                        Err(_) => return NativeCallOutcome::Unknown("deadline exceeded".into()),
                        Ok(Ok(message)) => {
                            let page = crate::HistoryPage {
                                head_cursor: None,
                                messages: message.into_iter().collect(),
                                next_cursor: None,
                                complete: true,
                            };
                            return NativeCallOutcome::Value(
                                ReceiptState::Confirmed,
                                serde_json::to_value(page).unwrap_or(serde_json::Value::Null),
                            );
                        }
                        Ok(Err(AdapterError::Unsupported)) => {}
                        Ok(Err(error)) => return NativeCallOutcome::from_error(error),
                    }
                }
                let call = attached
                    .connection
                    .read_history_at(&native, cursor, cut, limit);
                match tokio::time::timeout(deadline, call).await {
                    Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
                    Ok(Ok(page)) => NativeCallOutcome::Value(
                        ReceiptState::Confirmed,
                        serde_json::to_value(page).unwrap_or(serde_json::Value::Null),
                    ),
                    Ok(Err(error)) => NativeCallOutcome::from_error(error),
                }
            }
            OperationKind::ReadMessageReply => {
                let submitted = match &operation.payload {
                    OperationPayload::MessageReply { submitted } => submitted.as_str(),
                    _ => {
                        return NativeCallOutcome::Rejected(
                            RejectCode::InvalidRequest,
                            "message reply requires a submitted id".into(),
                        )
                    }
                };
                // The send journal is the authoritative submission index. A
                // confirmed send records its native identity; a row that never
                // reached that point stays pending or uncertain.
                if let Ok(Some(row)) =
                    self.store
                        .journal_for_session(authority, submitted, &session.public_id)
                {
                    match row.state {
                        JournalState::Admitted => {
                            return NativeCallOutcome::Value(
                                ReceiptState::Confirmed,
                                serde_json::json!({"state": "pending"}),
                            )
                        }
                        JournalState::Confirmed => {
                            if let Some(raw) = row.result.as_deref() {
                                if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
                                    let message_id =
                                        value.get("message_id").and_then(|value| value.as_str());
                                    let source_locator = value
                                        .get("source_locator")
                                        .and_then(|value| value.as_str());
                                    let projection_id =
                                        value.get("projection_id").and_then(|value| value.as_str());
                                    if let (
                                        Some(message_id),
                                        Some(source_locator),
                                        Some(projection_id),
                                    ) = (message_id, source_locator, projection_id)
                                    {
                                        return NativeCallOutcome::Value(
                                            ReceiptState::Confirmed,
                                            serde_json::json!({
                                                "state": "committed",
                                                "message_id": message_id,
                                                "source_locator": source_locator,
                                                "projection_id": projection_id,
                                            }),
                                        );
                                    }
                                }
                            }
                        }
                        _ => {
                            return NativeCallOutcome::Value(
                                ReceiptState::Confirmed,
                                serde_json::json!({"state": "uncertain"}),
                            )
                        }
                    }
                }
                let native = NativeSessionId(session.native_id.clone());
                let call = attached.connection.read_message_reply(&native, submitted);
                match tokio::time::timeout(deadline, call).await {
                    Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
                    Ok(Ok(evidence)) => NativeCallOutcome::Value(
                        ReceiptState::Confirmed,
                        serde_json::to_value(evidence).unwrap_or(serde_json::Value::Null),
                    ),
                    // The Hub may still answer from its journal; a source that
                    // cannot correlate the submission is honestly uncertain.
                    Ok(Err(AdapterError::Unsupported)) => NativeCallOutcome::Value(
                        ReceiptState::Confirmed,
                        serde_json::json!({"state": "uncertain"}),
                    ),
                    Ok(Err(error)) => NativeCallOutcome::from_error(error),
                }
            }
            OperationKind::ReadState | OperationKind::ReadModel => {
                let native = NativeSessionId(session.native_id.clone());
                let call = attached.connection.read_state(&native);
                match tokio::time::timeout(deadline, call).await {
                    Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
                    Ok(Ok(state)) => NativeCallOutcome::Value(
                        ReceiptState::Confirmed,
                        serde_json::to_value(state).unwrap_or(serde_json::Value::Null),
                    ),
                    Ok(Err(error)) => NativeCallOutcome::from_error(error),
                }
            }
            OperationKind::QueueList => {
                let native = NativeSessionId(session.native_id.clone());
                let call = attached.connection.queue(&native);
                match tokio::time::timeout(deadline, call).await {
                    Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
                    Ok(Ok(entries)) => NativeCallOutcome::Value(
                        ReceiptState::Confirmed,
                        serde_json::to_value(entries).unwrap_or(serde_json::Value::Null),
                    ),
                    Ok(Err(error)) => NativeCallOutcome::from_error(error),
                }
            }
            _ => {
                let command = match native_command(operation, session) {
                    Ok(command) => command,
                    Err(error) => return NativeCallOutcome::from_hub_error(&error),
                };
                let call = attached.connection.execute(command);
                match tokio::time::timeout(deadline, call).await {
                    Err(_) => NativeCallOutcome::Unknown("deadline exceeded".into()),
                    Ok(Ok(crate::types::ExecutionOutcome::Rejected {
                        code: RejectCode::InvalidRequest,
                        ..
                    })) if operation.kind == OperationKind::SetModel => {
                        NativeCallOutcome::Rejected(
                            RejectCode::InvalidRequest,
                            "invalid_request".into(),
                        )
                    }
                    Ok(Ok(crate::types::ExecutionOutcome::Rejected {
                        code: RejectCode::Conflict,
                        ..
                    })) if operation.kind == OperationKind::QueuePromote => {
                        NativeCallOutcome::Rejected(RejectCode::Conflict, "conflict".into())
                    }
                    Ok(Ok(outcome)) => NativeCallOutcome::from(outcome),
                    Ok(Err(error)) => NativeCallOutcome::from_error(error),
                }
            }
        }
    }

    fn finish_native(
        &self,
        authority: &str,
        grant: &Grant,
        operation: &RoutedOperation,
        outcome: NativeCallOutcome,
        instance: Option<String>,
        session: Option<PublicSessionId>,
    ) -> HubResult<OperationReceipt> {
        let state = outcome.state();
        let code = outcome.code();
        let detail = outcome.detail();
        let mut result = outcome.result();
        // An attachment open mints a public handle bound to this grant,
        // session and incarnation; the native handle never leaves the Host, and
        // the durable receipt stores only the public handle so recovery returns
        // the same usable value.
        if state == JournalState::Confirmed && operation.kind == OperationKind::AttachmentOpen {
            if let Some(native_handle) = result
                .as_ref()
                .and_then(|value| value.get("native_receipt"))
                .and_then(|value| value.as_str())
            {
                if let (Some(instance), Some(session)) = (instance.as_deref(), session.as_ref()) {
                    if let Ok(Some(row)) = self.store.instance_by_public(authority, instance) {
                        let handle = random_hex(16);
                        self.store.insert_attachment(
                            authority,
                            &handle,
                            &grant.grant_id,
                            &row.registration,
                            &row.incarnation,
                            session.as_str(),
                            native_handle,
                            row.visibility_generation,
                        )?;
                        result = Some(serde_json::json!({ "handle": handle }));
                    }
                }
            }
        }
        if state == JournalState::Confirmed && operation.kind == OperationKind::AttachmentClose {
            if let OperationPayload::AttachmentClose { handle, .. } = &operation.payload {
                self.store.close_attachment(authority, handle)?;
            }
        }
        let persisted = self.finish(
            authority,
            grant,
            operation,
            state,
            code,
            Some(&detail),
            result.as_ref(),
        );
        if persisted.is_err() && operation.kind == OperationKind::Fork {
            // The admitted row is the only durable evidence when persisting
            // the outcome fails. Keep it recoverable without replaying fork.
            return Ok(OperationReceipt {
                operation_id: operation.operation_id.clone(),
                state: ReceiptState::Admitted,
                instance,
                session,
                detail: None,
                result: None,
            });
        }
        persisted?;
        Ok(OperationReceipt {
            operation_id: operation.operation_id.clone(),
            state: receipt_state(state),
            instance,
            session,
            detail: Some(detail),
            result,
        })
    }
}

struct ResolvedTarget {
    instance: InstanceRow,
    session: Option<SessionRow>,
    attachment: Option<AttachmentRow>,
}

/// Native call outcome normalized for journaling.
#[derive(Clone, Debug)]
enum NativeCallOutcome {
    Confirmed(serde_json::Value),
    Rejected(RejectCode, String),
    Unknown(String),
    Value(ReceiptState, serde_json::Value),
}

impl NativeCallOutcome {
    fn from(outcome: crate::types::ExecutionOutcome) -> Self {
        match outcome {
            crate::types::ExecutionOutcome::Confirmed(receipt) => Self::Confirmed(
                serde_json::to_value(receipt).unwrap_or_else(|_| serde_json::json!({})),
            ),
            crate::types::ExecutionOutcome::Rejected { code, .. } => {
                Self::Rejected(code, "source rejected the operation".into())
            }
            crate::types::ExecutionOutcome::Unknown { .. } => {
                Self::Unknown("native outcome is uncertain".into())
            }
        }
    }

    fn from_error(error: AdapterError) -> Self {
        match error {
            AdapterError::Unsupported => {
                Self::Rejected(RejectCode::Unsupported, "unsupported by source".into())
            }
            AdapterError::CreateWorkspaceNotFound => {
                Self::Rejected(RejectCode::NotFound, "create_workspace_not_found".into())
            }
            AdapterError::CreatePresetNotFound => {
                Self::Rejected(RejectCode::NotFound, "create_preset_not_found".into())
            }
            AdapterError::AttachmentRejected(_) => {
                Self::Rejected(RejectCode::ScopeDenied, "attachment was rejected".into())
            }
            AdapterError::Unauthorized => Self::Rejected(
                RejectCode::ScopeDenied,
                "source authorization failed".into(),
            ),
            AdapterError::Transport(_)
            | AdapterError::Protocol(_)
            | AdapterError::ResponseTooLarge
            | AdapterError::Internal(_) => Self::Unknown("native outcome is uncertain".into()),
        }
    }

    fn from_hub_error(error: &HubError) -> Self {
        match error {
            HubError::InvalidRequest(_) => {
                Self::Rejected(RejectCode::InvalidRequest, "invalid native request".into())
            }
            HubError::ScopeDenied => Self::Rejected(RejectCode::ScopeDenied, "scope denied".into()),
            _ => Self::Unknown("native outcome is uncertain".into()),
        }
    }

    fn state(&self) -> JournalState {
        match self {
            Self::Confirmed(_) | Self::Value(ReceiptState::Confirmed, _) => JournalState::Confirmed,
            Self::Value(ReceiptState::Rejected, _) | Self::Rejected(..) => JournalState::Rejected,
            Self::Value(ReceiptState::Unknown, _) | Self::Unknown(_) => JournalState::Unknown,
            Self::Value(ReceiptState::Denied, _) => JournalState::Denied,
            _ => JournalState::Unknown,
        }
    }

    fn code(&self) -> Option<RejectCode> {
        match self {
            Self::Rejected(code, _) => Some(*code),
            Self::Value(ReceiptState::Rejected, _) => Some(RejectCode::Internal),
            _ => None,
        }
    }

    fn detail(&self) -> String {
        match self {
            Self::Confirmed(_) => "source confirmed acceptance".into(),
            Self::Rejected(_, detail) => detail.clone(),
            Self::Unknown(detail) => detail.clone(),
            Self::Value(state, _) => format!("read {state:?}"),
        }
    }

    fn result(&self) -> Option<serde_json::Value> {
        match self {
            Self::Confirmed(value) => Some(value.clone()),
            Self::Value(_, value) => Some(value.clone()),
            _ => None,
        }
    }
}

fn native_command(operation: &RoutedOperation, session: &SessionRow) -> HubResult<NativeCommand> {
    let session_id = NativeSessionId(session.native_id.clone());
    Ok(match &operation.payload {
        OperationPayload::SendText { text, images } => NativeCommand::Send {
            request_id: operation.operation_id.clone(),
            session: session_id,
            input: if images.is_empty() {
                TurnInput::Text(text.clone())
            } else {
                TurnInput::WithImages {
                    text: text.clone(),
                    images: images.clone(),
                }
            },
        },
        OperationPayload::Deliver { text, images, mode } => NativeCommand::Send {
            request_id: operation.operation_id.clone(),
            session: session_id,
            input: TurnInput::Deliver {
                text: text.clone(),
                images: images.clone(),
                mode: *mode,
            },
        },
        OperationPayload::Steer { turn, text } => NativeCommand::Send {
            request_id: operation.operation_id.clone(),
            session: session_id,
            input: TurnInput::Steer {
                turn: NativeTurnId(turn.clone()),
                text: text.clone(),
            },
        },
        OperationPayload::Interrupt { turn } => NativeCommand::Interrupt {
            session: session_id,
            turn: turn.clone().map(NativeTurnId),
        },
        OperationPayload::Fork { from_turn } => NativeCommand::Fork {
            session: session_id,
            from_turn: from_turn.clone().map(NativeTurnId),
        },
        OperationPayload::SetModel { model, effort } => NativeCommand::SetModel {
            session: session_id,
            model: model.clone(),
            effort: effort.clone(),
        },
        OperationPayload::QueueEdit { item, text } => NativeCommand::QueueEdit {
            session: session_id,
            item: item.clone(),
            text: text.clone(),
        },
        OperationPayload::QueueRemove { item } => NativeCommand::QueueRemove {
            session: session_id,
            item: item.clone(),
        },
        OperationPayload::QueuePromote { item } => NativeCommand::QueuePromote {
            session: session_id,
            item: item.clone(),
        },
        OperationPayload::AttachmentOpen { attachment } => NativeCommand::AttachmentOpen {
            session: session_id,
            attachment: attachment.clone(),
        },
        OperationPayload::AttachmentPull {
            handle,
            offset,
            len,
        } => NativeCommand::AttachmentPull {
            handle: handle.clone(),
            offset: *offset,
            len: *len,
        },
        OperationPayload::AttachmentClose { handle } => NativeCommand::AttachmentClose {
            handle: handle.clone(),
        },
        _ => {
            return Err(HubError::InvalidRequest(
                "operation has no native command".into(),
            ))
        }
    })
}

fn payload_matches(kind: &OperationKind, payload: &OperationPayload) -> bool {
    matches!(
        (kind, payload),
        (
            OperationKind::ReadHistory,
            OperationPayload::ReadHistory { .. }
        ) | (
            OperationKind::ReadMessageReply,
            OperationPayload::MessageReply { .. }
        ) | (
            OperationKind::CreateSession,
            OperationPayload::Create { .. }
        ) | (
            OperationKind::Send,
            OperationPayload::SendText { .. } | OperationPayload::Deliver { .. }
        ) | (OperationKind::Send, OperationPayload::Steer { .. })
            | (OperationKind::Interrupt, OperationPayload::Interrupt { .. })
            | (OperationKind::Fork, OperationPayload::Fork { .. })
            | (OperationKind::SetModel, OperationPayload::SetModel { .. })
            | (OperationKind::Approve, OperationPayload::Approval { .. })
            | (
                OperationKind::AnswerQuestion,
                OperationPayload::Question { .. }
                    | OperationPayload::BatchQuestion(_)
                    | OperationPayload::CancelBatchQuestion(_)
            )
            | (OperationKind::QueueEdit, OperationPayload::QueueEdit { .. })
            | (
                OperationKind::QueueRemove,
                OperationPayload::QueueRemove { .. }
            )
            | (
                OperationKind::QueuePromote,
                OperationPayload::QueuePromote { .. }
            )
            | (
                OperationKind::AttachmentOpen,
                OperationPayload::AttachmentOpen { .. }
            )
            | (
                OperationKind::AttachmentPull,
                OperationPayload::AttachmentPull { .. }
            )
            | (
                OperationKind::AttachmentClose,
                OperationPayload::AttachmentClose { .. }
            )
            | (OperationKind::ListModels, OperationPayload::ListModels)
            | (OperationKind::QueueList, OperationPayload::QueueList)
            | (OperationKind::ReadState, OperationPayload::None)
            | (OperationKind::ReadModel, OperationPayload::None)
            | (OperationKind::ListInstances, OperationPayload::None)
            | (OperationKind::ListSessions, OperationPayload::None)
            | (OperationKind::Watch, OperationPayload::None)
            | (OperationKind::Unknown(_), _)
    )
}

fn is_mutating(kind: &OperationKind) -> bool {
    matches!(
        kind,
        OperationKind::Send
            | OperationKind::Interrupt
            | OperationKind::Fork
            | OperationKind::SetModel
            | OperationKind::QueueEdit
            | OperationKind::QueueRemove
            | OperationKind::QueuePromote
            | OperationKind::Approve
            | OperationKind::AnswerQuestion
    )
}

fn operation_digest(operation: &RoutedOperation) -> HubResult<String> {
    digest_with_payload(operation, &operation.payload)
}

fn digest_with_payload(
    operation: &RoutedOperation,
    payload: &OperationPayload,
) -> HubResult<String> {
    #[derive(Serialize)]
    struct Canonical<'a> {
        protocol_version: u32,
        target: &'a OperationTarget,
        kind: &'a OperationKind,
        payload: &'a OperationPayload,
    }
    let canonical = Canonical {
        protocol_version: operation.protocol_version,
        target: &operation.target,
        kind: &operation.kind,
        payload,
    };
    let encoded = serde_json::to_vec(&canonical)
        .map_err(|error| HubError::InvalidRequest(error.to_string()))?;
    let mut hasher = Sha256::new();
    hasher.update(b"whalerein/hub-operation/v1");
    hasher.update([0u8]);
    hasher.update(encoded);
    Ok(hex::encode(hasher.finalize()))
}

fn duplicate_receipt(
    operation: &RoutedOperation,
    row: &JournalRow,
    digest: &str,
) -> HubResult<OperationReceipt> {
    if row.digest != digest {
        // Earlier wire sends were journaled without a delivery mode. An
        // exact legacy match may recover its old receipt without dispatch.
        let legacy = match &operation.payload {
            OperationPayload::Deliver { text, images, .. } => digest_with_payload(
                operation,
                &OperationPayload::SendText {
                    text: text.clone(),
                    images: images.clone(),
                },
            )?,
            _ => return Err(HubError::OperationConflict(operation.operation_id.clone())),
        };
        if row.digest != legacy {
            return Err(HubError::OperationConflict(operation.operation_id.clone()));
        }
    }
    Ok(receipt_from_journal(row))
}

fn receipt_from_journal(row: &JournalRow) -> OperationReceipt {
    OperationReceipt {
        operation_id: row.operation_id.clone(),
        state: receipt_state(row.state),
        instance: row.instance_public.clone(),
        session: row
            .public_session
            .as_deref()
            .and_then(|value| PublicSessionId::from_hex(value).ok()),
        detail: row.detail.clone(),
        result: row
            .result
            .as_deref()
            .and_then(|value| serde_json::from_str(value).ok()),
    }
}

fn receipt_state(state: JournalState) -> ReceiptState {
    match state {
        JournalState::Admitted => ReceiptState::Admitted,
        JournalState::Confirmed => ReceiptState::Confirmed,
        JournalState::Rejected => ReceiptState::Rejected,
        JournalState::Unknown => ReceiptState::Unknown,
        JournalState::Denied => ReceiptState::Denied,
        JournalState::FailedBeforeDispatch => ReceiptState::FailedBeforeDispatch,
    }
}

fn state_label(state: JournalState) -> &'static str {
    match state {
        JournalState::Admitted => "admitted",
        JournalState::Confirmed => "confirmed",
        JournalState::Rejected => "rejected",
        JournalState::Unknown => "unknown",
        JournalState::Denied => "denied",
        JournalState::FailedBeforeDispatch => "failed_before_dispatch",
    }
}

fn denial_for(error: &HubError) -> (JournalState, Option<RejectCode>, &'static str) {
    match error {
        HubError::NotChecked => (
            JournalState::Denied,
            Some(RejectCode::ScopeDenied),
            "instance_not_checked",
        ),
        HubError::AgentConflict => (
            JournalState::Denied,
            Some(RejectCode::Conflict),
            "agent_conflict",
        ),
        HubError::Offline => (
            JournalState::Denied,
            Some(RejectCode::NotFound),
            "instance_offline",
        ),
        HubError::StaleTarget => (
            JournalState::Denied,
            Some(RejectCode::StaleTarget),
            "stale_target",
        ),
        HubError::ScopeDenied => (
            JournalState::Denied,
            Some(RejectCode::ScopeDenied),
            "scope_denied",
        ),
        HubError::Unsupported => (
            JournalState::Rejected,
            Some(RejectCode::Unsupported),
            "capability_missing",
        ),
        HubError::SelectionRequired => (
            JournalState::Rejected,
            Some(RejectCode::InvalidRequest),
            "selection_required",
        ),
        HubError::InstanceUnavailable => (
            JournalState::Rejected,
            Some(RejectCode::NotFound),
            "instance_unavailable",
        ),
        HubError::InstanceNotFound => (
            JournalState::Denied,
            Some(RejectCode::NotFound),
            "instance_not_found",
        ),
        HubError::SessionNotFound => (
            JournalState::Denied,
            Some(RejectCode::NotFound),
            "session_not_found",
        ),
        HubError::Expired => (JournalState::Denied, Some(RejectCode::Expired), "expired"),
        HubError::AlreadyDecided => (
            JournalState::Denied,
            Some(RejectCode::Conflict),
            "already_decided",
        ),
        HubError::ApprovalNotFound | HubError::QuestionNotFound => (
            JournalState::Denied,
            Some(RejectCode::NotFound),
            "not_found",
        ),
        HubError::ApprovalGuardMismatch => (
            JournalState::Denied,
            Some(RejectCode::InvalidRequest),
            "approval_guard_mismatch",
        ),
        HubError::InvalidRequest(_) => (
            JournalState::Denied,
            Some(RejectCode::InvalidRequest),
            "invalid_request",
        ),
        _ => (JournalState::Denied, None, "denied"),
    }
}

fn normalize_answer(
    options: &[crate::types::QuestionOption],
    answer: &QuestionAnswer,
) -> QuestionAnswer {
    let selected = answer
        .selected
        .iter()
        .map(|selected| {
            options
                .iter()
                .find(|option| option.id == *selected || option.label == *selected)
                .map(|option| option.id.clone())
                .unwrap_or_else(|| selected.clone())
        })
        .collect();
    QuestionAnswer {
        selected,
        free_text: answer.free_text.clone(),
    }
}

fn valid_answer(
    options: &[crate::types::QuestionOption],
    allows_free_text: bool,
    answers: Option<usize>,
    answer: &QuestionAnswer,
) -> bool {
    if let Some(free_text) = &answer.free_text {
        if !allows_free_text && !free_text.is_empty() {
            return false;
        }
    }
    if answer.selected.len() > options.len() {
        return false;
    }
    for selected in &answer.selected {
        if !options.iter().any(|option| &option.id == selected) {
            return false;
        }
    }
    if let Some(expected) = answers {
        if answer.selected.len() != expected {
            return false;
        }
    }
    !(answer.selected.is_empty()
        && answer
            .free_text
            .as_deref()
            .map(str::is_empty)
            .unwrap_or(true))
}

fn error_kind(error: &AdapterError) -> &'static str {
    match error {
        AdapterError::CreateWorkspaceNotFound | AdapterError::CreatePresetNotFound => "not_found",
        AdapterError::Transport(_) => "transport",
        AdapterError::Protocol(_) => "protocol",
        AdapterError::Unsupported => "unsupported",
        AdapterError::Unauthorized => "unauthorized",
        AdapterError::ResponseTooLarge => "payload_too_large",
        AdapterError::AttachmentRejected(_) => "attachment",
        AdapterError::Internal(_) => "internal",
    }
}

fn question_digest(public_id: &str, version: i64) -> String {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(format!("whalerein/v2/question|{public_id}|{version}").as_bytes());
    hex::encode(hasher.finalize())
}

fn routed_question(row: crate::store::QuestionRow, instance: String) -> HubResult<RoutedQuestion> {
    Ok(RoutedQuestion {
        question_id: PublicQuestionId::from_hex(&row.public_id)
            .map_err(|_| crate::StoreError::Corrupt("invalid stored question ID".into()))?,
        session: PublicSessionId::from_hex(&row.public_session)
            .map_err(|_| crate::StoreError::Corrupt("invalid stored session ID".into()))?,
        prompt: row.prompt,
        options: row.options,
        allows_free_text: row.allows_free_text,
        answers: row.answers,
        version: row.version,
        expires_at_unix_ms: row.expires_at_unix_ms,
        digest_hex: question_digest(&row.public_id, row.version),
        instance,
        answered: row.answered,
    })
}

fn approval_row_digest(row: &crate::store::ApprovalRow) -> String {
    digest_hex(&approval_digest_v2(
        &row.public_id,
        &row.public_session,
        &row.tool_name,
        &row.call_id,
        &row.reason,
        "",
        "",
        "",
        "unavailable",
        row.version,
        row.expires_at_unix_ms,
    ))
}

fn routed_approval(row: crate::store::ApprovalRow, instance: String) -> HubResult<RoutedApproval> {
    let digest_hex = approval_row_digest(&row);
    Ok(RoutedApproval {
        approval_id: PublicApprovalId::from_hex(&row.public_id)
            .map_err(|_| crate::StoreError::Corrupt("invalid stored approval ID".into()))?,
        session: PublicSessionId::from_hex(&row.public_session)
            .map_err(|_| crate::StoreError::Corrupt("invalid stored session ID".into()))?,
        tool_name: row.tool_name,
        call_id: row.call_id,
        reason: row.reason,
        version: row.version,
        expires_at_unix_ms: row.expires_at_unix_ms,
        digest_hex,
        instance,
        decision: row.decision,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;

    use crate::adapter::{EndpointRef, InstallState};
    use crate::synthetic::{session, SyntheticAdapter, SyntheticInstanceSpec};

    #[test]
    fn delivery_mode_is_part_of_new_receipts_and_legacy_sends_remain_recoverable() {
        use crate::DeliveryMode;
        let mut operation = RoutedOperation {
            operation_id: "delivery".into(),
            protocol_version: 1,
            target: OperationTarget::Session(PublicSessionId::from_hex("01".repeat(16)).unwrap()),
            kind: OperationKind::Send,
            payload: OperationPayload::SendText {
                text: "fixture".into(),
                images: Vec::new(),
            },
            deadline_ms: 1000,
        };
        let legacy_digest = operation_digest(&operation).unwrap();
        let mut recorded = JournalRow {
            grant_id: "grant".into(),
            operation_id: operation.operation_id.clone(),
            digest: legacy_digest,
            kind: "send".into(),
            instance_public: None,
            public_session: None,
            incarnation: None,
            state: JournalState::Confirmed,
            code: None,
            detail: None,
            result: None,
        };
        operation.payload = OperationPayload::Deliver {
            text: "fixture".into(),
            images: Vec::new(),
            mode: DeliveryMode::EnqueueAfterRun,
        };
        let enqueue = operation_digest(&operation).unwrap();
        assert_eq!(
            duplicate_receipt(&operation, &recorded, &enqueue)
                .unwrap()
                .state,
            ReceiptState::Confirmed,
        );
        recorded.digest = enqueue;
        operation.payload = OperationPayload::Deliver {
            text: "fixture".into(),
            images: Vec::new(),
            mode: DeliveryMode::Steer,
        };
        let steer = operation_digest(&operation).unwrap();
        assert!(matches!(
            duplicate_receipt(&operation, &recorded, &steer),
            Err(HubError::OperationConflict(_))
        ));
    }

    struct StaticCandidateAdapter {
        product: &'static str,
        show_unavailable: bool,
        candidates: Vec<AgentCandidate>,
    }

    #[async_trait]
    impl AgentAdapter for StaticCandidateAdapter {
        fn product_key(&self) -> &'static str {
            self.product
        }

        fn keep_unavailable_candidates(&self) -> bool {
            self.show_unavailable
        }

        async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
            Ok(self.candidates.clone())
        }

        async fn attach(
            &self,
            _candidate: &AgentCandidate,
        ) -> Result<AttachedInstance, AdapterError> {
            Err(AdapterError::Unsupported)
        }
    }

    fn unavailable_candidate(
        fingerprint: &str,
        label: &str,
        install: InstallState,
        live: bool,
    ) -> AgentCandidate {
        AgentCandidate {
            product: "fake".into(),
            agent_key: format!("registration-{fingerprint}"),
            profile: label.into(),
            locator: None,
            display_hint: label.into(),
            instance_id: None,
            registration_key: format!("registration-{fingerprint}"),
            label: label.into(),
            endpoint: EndpointRef {
                fingerprint: fingerprint.into(),
                descriptor: String::new(),
            },
            store: StoreKind::Isolated,
            install,
            live,
        }
    }

    #[tokio::test]
    async fn owner_catalog_is_local_only_and_device_catalog_requires_a_grant() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = Hub::open(HubConfig::new(dir.path())).expect("open hub");
        hub.set_authority(
            crate::types::AuthorityId::parse("cloud:acct:ws").expect("authority"),
            ServiceMode::Cloud,
        )
        .expect("authority");
        let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
            "reg-a",
            "Instance A",
            "fp-a",
            StoreKind::Isolated,
        )
        .with_session(session("native-1", "One", true, true, None))]));
        hub.register_adapter(adapter.clone()).expect("adapter");
        let source = hub.discover().await.expect("discover").remove(0);
        hub.attach(&source).await.expect("attach");

        // Local owner sees the instance even before a device grant exists.
        let owner = hub.owner_catalog().expect("owner catalog");
        assert_eq!(owner.len(), 1);
        assert!(!owner[0].checked);
        assert!(hub.attach_state(&owner[0].public_id).is_some());
        let status = hub.service_status();
        assert_eq!(status.mode, Some(ServiceMode::Cloud));
        assert_eq!(status.protocol_version, CURRENT_PROTOCOL_VERSION);
        assert!(status.enrolled);

        let instance = &owner[0].public_id;
        assert!(matches!(
            hub.owner_session_for_native(instance, "native-1"),
            Err(HubError::SessionNotFound)
        ));
        hub.set_checked(instance, true).unwrap();
        hub.refresh_inventory(instance).await.unwrap();
        let visible = hub.owner_sessions(instance).unwrap();
        let alias = hub.owner_session_for_native(instance, "native-1").unwrap();
        assert_eq!(alias, visible.sessions[0].session_id);
        assert!(matches!(
            hub.owner_session_for_native(instance, "missing"),
            Err(HubError::SessionNotFound)
        ));

        // A device path without a grant discloses nothing.
        let device = DeviceId::parse("phone").expect("device");
        assert!(matches!(hub.catalog(&device), Err(HubError::Unauthorized)));
    }

    #[tokio::test]
    async fn unstable_agent_discovery_stays_local_and_cannot_be_shared() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
        hub.set_authority(
            crate::AuthorityId::parse("cloud:acct:ws").unwrap(),
            ServiceMode::Cloud,
        )
        .unwrap();
        let mut unstable = unavailable_candidate(
            "ambiguous-profile",
            "Unverified Codex",
            InstallState::Installed,
            true,
        );
        unstable.product = "codex".into();
        unstable.agent_key.clear();
        hub.register_adapter(Arc::new(StaticCandidateAdapter {
            product: "codex",
            show_unavailable: true,
            candidates: vec![unstable],
        }))
        .unwrap();

        let source = hub.discover().await.unwrap().remove(0);
        assert_eq!(source.candidate.label, "Unverified Codex");
        assert!(source.candidate.agent_key.is_empty());
        assert!(matches!(
            hub.attach(&source).await,
            Err(HubError::IdentityUnstable)
        ));
        assert!(hub.agent_for_source(&source).is_none());

        let device = DeviceId::parse("fixture-device").unwrap();
        hub.admit_cloud_device(
            &device,
            PublicKeyRef::from_public_key(&[5; 32]),
            crate::Rights::FULL,
        )
        .unwrap();
        assert!(hub.catalog(&device).unwrap().instances.is_empty());
        assert_eq!(hub.shared_agent_count().unwrap(), 0);
    }

    #[tokio::test]
    async fn owner_agent_incarnation_is_redacted_and_stays_in_its_authority() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
        let authority = crate::AuthorityId::parse("cloud:acct:ws").unwrap();
        hub.set_authority(authority.clone(), ServiceMode::Cloud)
            .unwrap();
        let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
            "private-profile-key",
            "Fixture",
            "endpoint-fingerprint",
            StoreKind::Isolated,
        )]));
        let mut candidate = adapter.candidate("private-profile-key").unwrap();
        candidate.endpoint.descriptor = "unix:/private/socket-fixture".into();
        hub.register_adapter(adapter).unwrap();
        let agent = hub.attach_candidate("synthetic", &candidate).await.unwrap();
        let source = DiscoveredSource {
            product_key: "synthetic".into(),
            can_start: false,
            candidate,
        };
        assert!(hub.has_source_incarnation(&agent.public_id, &source));
        let mut changed = source.clone();
        changed.candidate.endpoint.fingerprint = "changed-endpoint".into();
        assert!(!hub.has_source_incarnation(&agent.public_id, &changed));
        changed = source.clone();
        changed.candidate.instance_id = Some("replacement-incarnation".into());
        assert!(!hub.has_source_incarnation(&agent.public_id, &changed));
        let details = hub
            .owner_agent_incarnation(&agent.public_id)
            .unwrap()
            .unwrap();
        assert_eq!(details.endpoint, "Unix socket");
        assert_eq!(details.current_instance_id, agent.incarnation);
        assert!(details.started_at_unix_ms > 0);
        let json = serde_json::to_string(&details).unwrap();
        assert!(!json.contains("socket-fixture"));
        assert!(!json.contains("private-profile-key"));

        hub.set_checked(&agent.public_id, true).unwrap();
        assert!(matches!(
            hub.forget_agent(&agent.public_id),
            Err(HubError::InvalidRequest(_))
        ));
        hub.set_authority(
            crate::AuthorityId::parse("cloud:acct:another").unwrap(),
            ServiceMode::Cloud,
        )
        .unwrap();
        assert!(matches!(
            hub.owner_agent_incarnation(&agent.public_id),
            Err(HubError::InstanceNotFound)
        ));
        assert!(!hub.has_source_incarnation(&agent.public_id, &source));
        hub.set_authority(authority, ServiceMode::Cloud).unwrap();
        assert_eq!(hub.owner_agent_incarnation(&agent.public_id).unwrap(), None);
        assert!(hub.owner_catalog().unwrap()[0].checked);
    }

    #[tokio::test]
    async fn owner_catalog_and_incarnation_use_adapter_presentation() {
        struct BrandedAdapter(SyntheticAdapter);

        #[async_trait]
        impl AgentAdapter for BrandedAdapter {
            fn product_key(&self) -> &'static str {
                self.0.product_key()
            }

            fn display_name(&self) -> &'static str {
                "Studio Agent"
            }

            fn endpoint_label(&self) -> Option<&'static str> {
                Some("Local Studio bridge")
            }

            async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
                self.0.discover().await
            }

            async fn attach(
                &self,
                candidate: &AgentCandidate,
            ) -> Result<AttachedInstance, AdapterError> {
                self.0.attach(candidate).await
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
        hub.set_authority(
            crate::AuthorityId::standalone("fixture").unwrap(),
            ServiceMode::Standalone,
        )
        .unwrap();
        let adapter = BrandedAdapter(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
            "fixture-registration",
            "Desk",
            "fixture-endpoint",
            StoreKind::Isolated,
        )]));
        hub.register_adapter(Arc::new(adapter)).unwrap();
        let discovered = hub.discover().await.unwrap();
        let attached = hub.attach(&discovered[0]).await.unwrap();
        let catalog = hub.owner_catalog().unwrap();
        assert_eq!(catalog[0].public_id, attached.public_id);
        assert_eq!(catalog[0].label, "Studio Agent · Desk");
        let incarnation = hub
            .owner_agent_incarnation(&attached.public_id)
            .unwrap()
            .unwrap();
        assert_eq!(incarnation.endpoint, "Local Studio bridge");
    }

    #[tokio::test]
    async fn discovery_keeps_codex_candidates_that_cannot_attach_yet() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = Hub::open(HubConfig::new(dir.path())).expect("open hub");
        hub.set_authority(
            crate::types::AuthorityId::parse("cloud:acct:ws").expect("authority"),
            ServiceMode::Cloud,
        )
        .expect("authority");
        hub.register_adapter(Arc::new(StaticCandidateAdapter {
            product: "codex",
            show_unavailable: true,
            candidates: vec![
                unavailable_candidate("codex-missing", "Codex", InstallState::NotInstalled, false),
                unavailable_candidate(
                    "codex-unsupported",
                    "Codex (unsupported)",
                    InstallState::Unsupported,
                    false,
                ),
            ],
        }))
        .expect("codex adapter");
        // DSH behavior is unchanged: a product it cannot attach to is hidden.
        hub.register_adapter(Arc::new(StaticCandidateAdapter {
            product: "dsh",
            show_unavailable: false,
            candidates: vec![unavailable_candidate(
                "dsh-missing",
                "DSH · web · :3080",
                InstallState::NotInstalled,
                false,
            )],
        }))
        .expect("dsh adapter");

        let found = hub.discover().await.expect("discover");
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|source| source.product_key == "codex"));
        let codex = found
            .iter()
            .find(|source| source.candidate.label == "Codex")
            .expect("managed codex candidate");
        assert_eq!(codex.candidate.install, InstallState::NotInstalled);
        assert!(!codex.candidate.live);
        assert!(found
            .iter()
            .any(|source| source.candidate.install == InstallState::Unsupported));
    }

    #[test]
    fn cloud_pairing_admits_and_registers_the_transport_peer() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = Hub::open(HubConfig::new(dir.path())).expect("open hub");
        hub.set_authority(
            crate::types::AuthorityId::parse("cloud:acct:ws").expect("authority"),
            ServiceMode::Cloud,
        )
        .expect("authority");
        let device = DeviceId::parse("phone").expect("device");
        let key = [7u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN];
        let grant = hub.admit_cloud_paired(&device, &key).expect("admit");
        let peer = hub
            .transport_peer(&device)
            .expect("peer lookup")
            .expect("registered peer");
        assert_eq!(peer.0, key);
        assert_eq!(peer.1, grant.grant_id);
        let again = hub.admit_cloud_paired(&device, &key).expect("idempotent");
        assert_eq!(again.grant_id, grant.grant_id);
    }

    #[test]
    fn routed_approvals_project_public_ids_and_a_digest() {
        let row = crate::store::ApprovalRow {
            public_id: "0123456789abcdef0123456789abcdef".into(),
            registration: "reg".into(),
            incarnation: "inc".into(),
            public_session: "fedcba9876543210fedcba9876543210".into(),
            native_session: "native".into(),
            native_turn: None,
            native_id: "native-approval".into(),
            native_guard: "guard".into(),
            tool_name: "shell".into(),
            call_id: "call-1".into(),
            reason: "run".into(),
            version: 3,
            expires_at_unix_ms: 42,
            retired: false,
            active: true,
            decision: None,
            outcome: None,
        };
        let approval = routed_approval(row.clone(), "instance-1".into()).unwrap();
        assert_eq!(
            approval.approval_id.as_str(),
            "0123456789abcdef0123456789abcdef"
        );
        assert_eq!(
            approval.session.as_str(),
            "fedcba9876543210fedcba9876543210"
        );
        assert_eq!(approval.version, 3);
        assert_eq!(approval.expires_at_unix_ms, 42);
        assert_eq!(approval.digest_hex.len(), 64);

        let mut invalid_approval = row.clone();
        invalid_approval.public_id = "invalid".into();
        assert!(matches!(
            routed_approval(invalid_approval, "instance-1".into()),
            Err(HubError::Store(crate::StoreError::Corrupt(_)))
        ));
        let mut invalid_session = row;
        invalid_session.public_session = "invalid".into();
        assert!(matches!(
            routed_approval(invalid_session, "instance-1".into()),
            Err(HubError::Store(crate::StoreError::Corrupt(_)))
        ));
    }

    #[test]
    fn routed_questions_reject_corrupt_aliases() {
        let row = crate::store::QuestionRow {
            public_id: "0123456789abcdef0123456789abcdef".into(),
            registration: "reg".into(),
            incarnation: "inc".into(),
            public_session: "fedcba9876543210fedcba9876543210".into(),
            native_session: "native".into(),
            native_turn: None,
            native_id: "native-question".into(),
            native_guard: "guard".into(),
            prompt: "Continue?".into(),
            options: Vec::new(),
            allows_free_text: true,
            answers: None,
            version: 2,
            expires_at_unix_ms: 42,
            retired: false,
            active: true,
            answered: false,
            outcome: None,
        };
        let question = routed_question(row.clone(), "fixture".into()).unwrap();
        assert_eq!(question.question_id.as_str(), row.public_id);
        assert_eq!(question.session.as_str(), row.public_session);
        for (question_id, session_id) in [
            ("invalid", row.public_session.as_str()),
            (row.public_id.as_str(), "invalid"),
        ] {
            let corrupt = crate::store::QuestionRow {
                public_id: question_id.into(),
                public_session: session_id.into(),
                ..row.clone()
            };
            assert!(matches!(
                routed_question(corrupt, "fixture".into()),
                Err(HubError::Store(crate::StoreError::Corrupt(_)))
            ));
        }
    }
}

#[cfg(test)]
mod answer_validation_tests {
    use super::*;

    fn options() -> Vec<crate::types::QuestionOption> {
        vec![crate::types::QuestionOption {
            id: "a".into(),
            label: "Alpha".into(),
        }]
    }

    #[test]
    fn free_text_requires_source_permission() {
        let answer = QuestionAnswer {
            selected: Vec::new(),
            free_text: Some("custom".into()),
        };
        assert!(!valid_answer(&options(), false, None, &answer));
        assert!(valid_answer(&options(), true, None, &answer));
    }

    #[test]
    fn selected_answers_must_match_known_options_and_counts() {
        let unknown = QuestionAnswer {
            selected: vec!["missing".into()],
            free_text: None,
        };
        assert!(!valid_answer(&options(), false, None, &unknown));
        let empty = QuestionAnswer {
            selected: Vec::new(),
            free_text: None,
        };
        assert!(!valid_answer(&options(), false, None, &empty));
        let wrong_count = QuestionAnswer {
            selected: vec!["a".into()],
            free_text: None,
        };
        assert!(!valid_answer(&options(), false, Some(2), &wrong_count));
        assert!(valid_answer(&options(), false, Some(1), &wrong_count));
    }
}
