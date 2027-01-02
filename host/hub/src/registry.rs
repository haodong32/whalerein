//! Authority-scoped logical Agents and their verified live incarnations.
//!
//! One durable Agent can have several confirmed-live processes. The registry
//! blocks remote routing until the Agent again has exactly one live process.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::Mutex as AsyncMutex;

use crate::adapter::{AgentCandidate, AttachedInstance, EndpointRef};
use crate::error::{HubError, HubResult};
use crate::store::{Availability, InstanceRow, Store};
use crate::types::AuthorityId;
use crate::types::{CapabilitySet, StoreKind, VisibilityGeneration};
use crate::util::now_unix_ms;

const LIVE_PROBE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

/// Presentation-safe view of one enrolled instance.
#[derive(Clone)]
pub struct RegisteredInstance {
    pub public_id: String,
    pub product_key: String,
    pub label: String,
    pub incarnation: String,
    pub store: StoreKind,
    pub capabilities: CapabilitySet,
    pub availability: Availability,
    pub checked: bool,
    pub visibility_generation: VisibilityGeneration,
}

impl fmt::Debug for RegisteredInstance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredInstance")
            .field("public_id", &self.public_id)
            .field("product_key", &self.product_key)
            .field("label", &self.label)
            .field("availability", &self.availability)
            .field("checked", &self.checked)
            .field("visibility_generation", &self.visibility_generation)
            .finish_non_exhaustive()
    }
}

impl RegisteredInstance {
    fn from_row(row: &InstanceRow) -> Self {
        Self {
            public_id: row.public_id.clone(),
            product_key: row.product_key.clone(),
            label: row.label.clone(),
            incarnation: row.incarnation.clone(),
            store: row.store.clone(),
            capabilities: row.capabilities.clone(),
            availability: row.availability,
            checked: row.checked,
            visibility_generation: VisibilityGeneration(row.visibility_generation),
        }
    }
}

#[derive(Clone)]
struct LiveEntry {
    attached: Arc<AttachedInstance>,
    endpoint: EndpointRef,
}

type LiveAgents = HashMap<AuthorityId, HashMap<String, Vec<LiveEntry>>>;

/// Registry of durable registrations and live attachments.
pub struct Registry {
    store: Arc<Store>,
    live: Mutex<LiveAgents>,
    reconcile: AsyncMutex<()>,
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registry").finish_non_exhaustive()
    }
}

impl Registry {
    pub fn new(store: Arc<Store>) -> Self {
        Self {
            store,
            live: Mutex::new(HashMap::new()),
            reconcile: AsyncMutex::new(()),
        }
    }

    fn live_guard(&self) -> MutexGuard<'_, LiveAgents> {
        self.live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Resolve a verified attachment to its profile's logical Agent and
    /// reconcile all currently known incarnations.
    pub async fn register(
        &self,
        authority: &AuthorityId,
        product_key: &str,
        display_name: &str,
        candidate: &AgentCandidate,
        attached: AttachedInstance,
    ) -> HubResult<RegisteredInstance> {
        let identity = &attached.identity;
        if identity.product_key != product_key || candidate.product != product_key {
            return Err(HubError::Adapter(
                "adapter attached an identity for a different product".into(),
            ));
        }
        if identity.registration.is_empty() || identity.incarnation.is_empty() {
            return Err(HubError::Adapter(
                "adapter attachment is missing its runtime identity".into(),
            ));
        }
        if candidate
            .instance_id
            .as_ref()
            .is_some_and(|expected| *expected != identity.incarnation)
        {
            return Err(HubError::StaleTarget);
        }
        if candidate.agent_key.is_empty() {
            return Err(HubError::IdentityUnstable);
        }

        let _reconcile = self.reconcile.lock().await;
        let row =
            self.store
                .resolve_agent(authority.as_str(), display_name, candidate, &attached)?;
        let previous = self
            .live_guard()
            .get(authority)
            .and_then(|scope| scope.get(&row.public_id))
            .cloned()
            .unwrap_or_default();
        let mut live = Vec::new();
        let mut retired = Vec::new();
        for entry in previous {
            if entry.attached.identity.incarnation == identity.incarnation
                || entry.attached.connection.is_closed()
            {
                retired.push(entry);
                continue;
            }
            if tokio::time::timeout(LIVE_PROBE_DEADLINE, entry.attached.connection.probe_live())
                .await
                .unwrap_or(false)
            {
                live.push(entry);
            } else {
                retired.push(entry);
            }
        }
        live.push(LiveEntry {
            attached: Arc::new(attached),
            endpoint: candidate.endpoint.clone(),
        });
        let registered = self.update_live_set(authority, &row, live)?;
        drop(_reconcile);
        for entry in retired {
            entry.attached.connection.shutdown().await;
        }
        Ok(registered)
    }

    pub async fn resolve_conflict(&self, authority: &AuthorityId, agent_id: &str) -> HubResult<()> {
        let _reconcile = self.reconcile.lock().await;
        let row = self.instance_row(authority, agent_id)?;
        if row.availability != Availability::Conflict {
            return Ok(());
        }
        let previous = self
            .live_guard()
            .get(authority)
            .and_then(|scope| scope.get(agent_id))
            .cloned()
            .unwrap_or_default();
        let mut live = Vec::new();
        let mut retired = Vec::new();
        for entry in previous {
            if !entry.attached.connection.is_closed()
                && tokio::time::timeout(LIVE_PROBE_DEADLINE, entry.attached.connection.probe_live())
                    .await
                    .unwrap_or(false)
            {
                live.push(entry);
            } else {
                retired.push(entry);
            }
        }
        self.update_live_set(authority, &row, live)?;
        drop(_reconcile);
        for entry in retired {
            entry.attached.connection.shutdown().await;
        }
        Ok(())
    }

    fn update_live_set(
        &self,
        authority: &AuthorityId,
        row: &InstanceRow,
        live: Vec<LiveEntry>,
    ) -> HubResult<RegisteredInstance> {
        let (active, state) = match live.as_slice() {
            [] => (None, Availability::Offline),
            [entry] => (
                Some((entry.attached.as_ref(), &entry.endpoint)),
                Availability::Online,
            ),
            _ => (None, Availability::Conflict),
        };
        let updated = self
            .store
            .transition_agent(authority.as_str(), row, active, state)?;
        let mut registry = self.live_guard();
        if live.is_empty() {
            if let Some(scope) = registry.get_mut(authority) {
                scope.remove(&row.public_id);
            }
        } else {
            registry
                .entry(authority.clone())
                .or_default()
                .insert(row.public_id.clone(), live);
        }
        Ok(RegisteredInstance::from_row(&updated))
    }

    pub fn forget(&self, authority: &AuthorityId, agent_id: &str) -> HubResult<()> {
        let row = self.instance_row(authority, agent_id)?;
        if !self.store.forget_agent(authority.as_str(), &row)? {
            return Err(HubError::InvalidRequest(
                "disable sharing before forgetting an Agent".into(),
            ));
        }
        let removed = self
            .live_guard()
            .get_mut(authority)
            .and_then(|scope| scope.remove(agent_id))
            .unwrap_or_default();
        shutdown_detached(removed);
        Ok(())
    }

    pub fn has_incarnation(
        &self,
        authority: &AuthorityId,
        agent_id: &str,
        candidate: &AgentCandidate,
    ) -> bool {
        self.live_guard()
            .get(authority)
            .and_then(|scope| scope.get(agent_id))
            .is_some_and(|entries| {
                entries.iter().any(|entry| {
                    !entry.attached.connection.is_closed()
                        && entry.endpoint.fingerprint == candidate.endpoint.fingerprint
                        && candidate
                            .instance_id
                            .as_ref()
                            .is_none_or(|instance| &entry.attached.identity.incarnation == instance)
                })
            })
    }

    pub fn instance(
        &self,
        authority: &AuthorityId,
        public_id: &str,
    ) -> HubResult<RegisteredInstance> {
        let row = self
            .store
            .instance_by_public(authority.as_str(), public_id)?
            .ok_or(HubError::InstanceNotFound)?;
        Ok(RegisteredInstance::from_row(&row))
    }

    pub fn instance_row(&self, authority: &AuthorityId, public_id: &str) -> HubResult<InstanceRow> {
        self.store
            .instance_by_public(authority.as_str(), public_id)?
            .ok_or(HubError::InstanceNotFound)
    }

    pub fn rows(&self, authority: &AuthorityId) -> HubResult<Vec<InstanceRow>> {
        Ok(self.store.instances(authority.as_str())?)
    }

    /// Checked instances for the catalog, ordered by label.
    pub fn checked(&self, authority: &AuthorityId) -> HubResult<Vec<InstanceRow>> {
        let mut rows = self
            .store
            .instances(authority.as_str())?
            .into_iter()
            .filter(|row| row.checked)
            .collect::<Vec<_>>();
        rows.sort_by(|left, right| {
            left.label
                .cmp(&right.label)
                .then_with(|| left.public_id.cmp(&right.public_id))
        });
        Ok(rows)
    }

    /// Checked instances and the authority catalog generation they belong to,
    /// read as one snapshot and ordered by label.
    pub fn checked_snapshot(&self, authority: &AuthorityId) -> HubResult<(u64, Vec<InstanceRow>)> {
        let (generation, mut rows) = self.store.catalog_snapshot(authority.as_str())?;
        rows.sort_by(|left, right| {
            left.label
                .cmp(&right.label)
                .then_with(|| left.public_id.cmp(&right.public_id))
        });
        Ok((generation, rows))
    }

    pub fn all_snapshot(&self, authority: &AuthorityId) -> HubResult<(u64, Vec<InstanceRow>)> {
        let (generation, mut rows) = self.store.all_instances_snapshot(authority.as_str())?;
        rows.sort_by(|left, right| {
            left.label
                .cmp(&right.label)
                .then_with(|| left.public_id.cmp(&right.public_id))
        });
        Ok((generation, rows))
    }

    /// Change the checked set and advance the visibility generation.
    pub fn set_checked(
        &self,
        authority: &AuthorityId,
        public_id: &str,
        checked: bool,
    ) -> HubResult<VisibilityGeneration> {
        let row = self.instance_row(authority, public_id)?;
        let generation = self.store.set_instance_checked(
            authority.as_str(),
            public_id,
            checked,
            now_unix_ms(),
        )?;
        if !checked {
            self.store
                .deactivate_sessions(authority.as_str(), &row.registration)?;
            self.store
                .retire_approvals(authority.as_str(), &row.registration)?;
            self.store
                .retire_questions(authority.as_str(), &row.registration)?;
        }
        Ok(VisibilityGeneration(generation))
    }

    /// Record the owner's wider-store choice for this authority and store.
    pub fn set_store_consent(
        &self,
        authority: &AuthorityId,
        store_id: &str,
        granted: bool,
    ) -> HubResult<()> {
        self.store
            .set_store_consent(authority.as_str(), store_id, granted, now_unix_ms())?;
        self.store
            .bump_generations_for_store(authority.as_str(), store_id)?;
        Ok(())
    }

    /// The exact live incarnation, checked and at the expected generation.
    ///
    /// This is the fence immediately before a native call. A concurrent uncheck
    /// or reincarnation makes it fail instead of reaching the source.
    pub fn fence(
        &self,
        authority: &AuthorityId,
        public_id: &str,
        incarnation: &str,
        generation: u64,
    ) -> HubResult<Arc<AttachedInstance>> {
        let row = self.instance_row(authority, public_id)?;
        if !row.checked {
            return Err(HubError::NotChecked);
        }
        if row.availability == Availability::Conflict {
            return Err(HubError::AgentConflict);
        }
        if row.availability == Availability::Offline {
            return Err(HubError::Offline);
        }
        if row.visibility_generation != generation || row.incarnation != incarnation {
            return Err(HubError::StaleTarget);
        }
        let guard = self.live_guard();
        match guard
            .get(authority)
            .and_then(|scope| scope.get(public_id))
            .map(Vec::as_slice)
        {
            Some([entry])
                if entry.attached.identity.incarnation == incarnation
                    && !entry.attached.connection.is_closed() =>
            {
                Ok(entry.attached.clone())
            }
            _ => Err(HubError::Offline),
        }
    }

    /// Live connection regardless of generation, used by inventory refresh.
    pub fn live(
        &self,
        authority: &AuthorityId,
        public_id: &str,
    ) -> HubResult<Option<Arc<AttachedInstance>>> {
        let row = self.instance_row(authority, public_id)?;
        self.live_for_row(authority, &row)
    }

    /// Live connection for an already-loaded row.
    ///
    /// Catalog projection uses the row from its snapshot, so presence agrees
    /// with the availability and generation reported in the same catalog.
    pub fn live_for_row(
        &self,
        authority: &AuthorityId,
        row: &InstanceRow,
    ) -> HubResult<Option<Arc<AttachedInstance>>> {
        if !matches!(row.availability, Availability::Online | Availability::Stale) {
            return Ok(None);
        }
        let guard = self.live_guard();
        Ok(
            match guard
                .get(authority)
                .and_then(|scope| scope.get(&row.public_id))
                .map(Vec::as_slice)
            {
                Some([entry])
                    if entry.attached.identity.incarnation == row.incarnation
                        && !entry.attached.connection.is_closed() =>
                {
                    Some(entry.attached.clone())
                }
                _ => None,
            },
        )
    }

    /// Whether this instance may still publish at the captured generation.
    pub fn is_publishable(
        &self,
        authority: &str,
        public_id: &str,
        incarnation: &str,
        generation: u64,
    ) -> bool {
        let Ok(Some(row)) = self.store.instance_by_public(authority, public_id) else {
            return false;
        };
        row.checked
            && matches!(row.availability, Availability::Online | Availability::Stale)
            && row.visibility_generation == generation
            && row.incarnation == incarnation
    }

    /// A live instance became unreachable. Membership stays visible but stale.
    pub fn mark_offline(&self, authority: &AuthorityId, public_id: &str) -> HubResult<()> {
        let row = self.instance_row(authority, public_id)?;
        let removed = self
            .live_guard()
            .get_mut(authority)
            .and_then(|scope| scope.remove(public_id))
            .unwrap_or_default();
        shutdown_detached(removed);
        self.store.set_instance_availability(
            authority.as_str(),
            public_id,
            Availability::Offline,
            now_unix_ms(),
        )?;
        self.store
            .mark_sessions_stale(authority.as_str(), &row.registration)?;
        Ok(())
    }

    /// Forget all live handles, e.g. when the authority changes or the Hub quits.
    pub fn clear_live(&self) {
        let removed = self.take_all_live();
        shutdown_detached(removed);
    }

    /// Deterministically detach and await `shutdown()` on every live handle.
    pub async fn clear_live_and_shutdown(&self) {
        let removed = self.take_all_live();
        for entry in removed {
            entry.attached.connection.shutdown().await;
        }
    }

    fn take_all_live(&self) -> Vec<LiveEntry> {
        let mut guard = self.live_guard();
        let mut removed = Vec::new();
        for (_, scope) in guard.drain() {
            for (_, entries) in scope {
                removed.extend(entries);
            }
        }
        removed
    }

    /// Mark every stored instance offline, e.g. after a Hub restart.
    pub fn mark_all_offline(&self, authority: &AuthorityId) -> HubResult<()> {
        let removed: Vec<LiveEntry> = self
            .live_guard()
            .remove(authority)
            .map(|scope| scope.into_values().flatten().collect())
            .unwrap_or_default();
        shutdown_detached(removed);
        self.store.set_all_offline(authority.as_str())?;
        Ok(())
    }

    /// Number of live attachments, for tests and diagnostics.
    pub fn live_count(&self) -> usize {
        self.live_guard().values().map(HashMap::len).sum()
    }
}

fn shutdown_detached(entries: Vec<LiveEntry>) {
    if entries.is_empty() {
        return;
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            for entry in entries {
                entry.attached.connection.shutdown().await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{
        AgentConnection, AttachedInstance, EndpointRef, ModelCatalog, WatchStream,
    };
    use crate::types::{
        ApprovalRequest, CapabilitySet, Completeness, Decision, HistoryCursor, HistoryPage,
        InstanceIdentity, Interests, NativeCommand, NativeSessionId, OperationKind, QuestionAnswer,
        QuestionRequest, RuntimeState, SessionPage,
    };
    use async_trait::async_trait;
    use std::sync::Arc;

    struct FakeConnection {
        identity: InstanceIdentity,
        capabilities: CapabilitySet,
        live: Arc<std::sync::atomic::AtomicBool>,
        closed: Arc<std::sync::atomic::AtomicBool>,
        shutdown_called: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl AgentConnection for FakeConnection {
        fn identity(&self) -> &InstanceIdentity {
            &self.identity
        }
        fn capabilities(&self) -> &CapabilitySet {
            &self.capabilities
        }
        fn is_closed(&self) -> bool {
            self.closed.load(std::sync::atomic::Ordering::SeqCst)
        }
        async fn probe_live(&self) -> bool {
            !self.is_closed() && self.live.load(std::sync::atomic::Ordering::SeqCst)
        }
        async fn shutdown(&self) {
            self.shutdown_called
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        async fn list_sessions(
            &self,
            _cursor: Option<String>,
        ) -> Result<SessionPage, crate::adapter::AdapterError> {
            Ok(SessionPage {
                sessions: Vec::new(),
                next_cursor: None,
                completeness: Completeness::Complete,
            })
        }
        async fn read_history(
            &self,
            _session: &NativeSessionId,
            _cursor: Option<HistoryCursor>,
            _limit: usize,
        ) -> Result<HistoryPage, crate::adapter::AdapterError> {
            Ok(HistoryPage {
                head_cursor: None,
                messages: Vec::new(),
                next_cursor: None,
                complete: true,
            })
        }
        async fn read_state(
            &self,
            _session: &NativeSessionId,
        ) -> Result<RuntimeState, crate::adapter::AdapterError> {
            Err(crate::adapter::AdapterError::Unsupported)
        }
        async fn watch(
            &self,
            _session: &NativeSessionId,
            _interests: Interests,
        ) -> Result<WatchStream, crate::adapter::AdapterError> {
            Err(crate::adapter::AdapterError::Unsupported)
        }
        async fn models(
            &self,
            _session: &NativeSessionId,
        ) -> Result<ModelCatalog, crate::adapter::AdapterError> {
            Ok(ModelCatalog::default())
        }
        async fn queue(
            &self,
            _session: &NativeSessionId,
        ) -> Result<crate::QueueSnapshot, crate::adapter::AdapterError> {
            Ok(crate::QueueSnapshot {
                available: true,
                running: false,
                entries: Vec::new(),
            })
        }
        async fn approvals(
            &self,
            _session: Option<&NativeSessionId>,
        ) -> Result<Vec<ApprovalRequest>, crate::adapter::AdapterError> {
            Ok(Vec::new())
        }
        async fn questions(
            &self,
            _session: Option<&NativeSessionId>,
        ) -> Result<Vec<QuestionRequest>, crate::adapter::AdapterError> {
            Ok(Vec::new())
        }
        async fn execute(
            &self,
            _command: NativeCommand,
        ) -> Result<crate::types::ExecutionOutcome, crate::adapter::AdapterError> {
            Err(crate::adapter::AdapterError::Unsupported)
        }
        async fn resolve_approval(
            &self,
            _request: &ApprovalRequest,
            _decision: Decision,
        ) -> Result<crate::types::ExecutionOutcome, crate::adapter::AdapterError> {
            Err(crate::adapter::AdapterError::Unsupported)
        }
        async fn answer_question(
            &self,
            _request: &QuestionRequest,
            _answer: QuestionAnswer,
        ) -> Result<crate::types::ExecutionOutcome, crate::adapter::AdapterError> {
            Err(crate::adapter::AdapterError::Unsupported)
        }
    }

    fn fixture() -> (tempfile::TempDir, Registry, AuthorityId) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Arc::new(Store::open(&dir.path().join("hub.sqlite")).expect("store"));
        let registry = Registry::new(store);
        let authority = AuthorityId::parse("cloud:acct:ws").expect("authority");
        (dir, registry, authority)
    }

    fn candidate(registration: &str, fingerprint: &str) -> AgentCandidate {
        AgentCandidate {
            product: "synthetic".into(),
            agent_key: registration.into(),
            profile: "web".into(),
            locator: None,
            display_hint: "web".into(),
            instance_id: None,
            registration_key: registration.to_string(),
            label: "Instance".into(),
            endpoint: EndpointRef {
                fingerprint: fingerprint.into(),
                descriptor: "descriptor".into(),
            },
            store: StoreKind::Isolated,
            install: crate::adapter::InstallState::Installed,
            live: true,
        }
    }

    fn attached(registration: &str, incarnation: &str, fingerprint: &str) -> AttachedInstance {
        attached_with_liveness(registration, incarnation, fingerprint).0
    }

    fn attached_with_liveness(
        registration: &str,
        incarnation: &str,
        _fingerprint: &str,
    ) -> (AttachedInstance, Arc<std::sync::atomic::AtomicBool>) {
        let identity = InstanceIdentity {
            product_key: "synthetic".into(),
            registration: registration.into(),
            incarnation: incarnation.into(),
            label: "Instance".into(),
            store: StoreKind::Isolated,
        };
        let capabilities: CapabilitySet = [OperationKind::ListSessions, OperationKind::ReadHistory]
            .into_iter()
            .collect();
        let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let connection = FakeConnection {
            identity: identity.clone(),
            capabilities: capabilities.clone(),
            live: live.clone(),
            closed,
            shutdown_called: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        (
            AttachedInstance {
                identity,
                capabilities,
                features: Default::default(),
                connection: Arc::new(connection),
            },
            live,
        )
    }

    #[tokio::test]
    async fn same_agent_and_runtime_deduplicate_across_endpoints() {
        let (_dir, registry, authority) = fixture();
        let first = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("same-profile", "fp-1"),
                attached("reg-a", "inc-1", "fp-1"),
            )
            .await
            .unwrap();
        let second = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("same-profile", "fp-2"),
                attached("reg-b", "inc-1", "fp-2"),
            )
            .await
            .unwrap();
        assert_eq!(first.public_id, second.public_id);
        assert_eq!(first.label, second.label);
        assert_eq!(first.visibility_generation, second.visibility_generation);
        assert_eq!(registry.live_count(), 1);
    }

    #[tokio::test]
    async fn crash_then_restart_preserves_identity_and_does_not_conflict() {
        let (_dir, registry, authority) = fixture();
        let (original, live) = attached_with_liveness("reg-a", "inc-1", "fp-1");
        let first = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("same-profile", "fp-1"),
                original,
            )
            .await
            .unwrap();
        registry
            .set_checked(&authority, &first.public_id, true)
            .unwrap();
        live.store(false, std::sync::atomic::Ordering::SeqCst);
        let replacement = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("same-profile", "fp-2"),
                attached("reg-b", "inc-2", "fp-2"),
            )
            .await
            .unwrap();
        assert_eq!(first.public_id, replacement.public_id);
        assert!(replacement.checked);
        assert_eq!(replacement.availability, Availability::Online);
        assert_eq!(replacement.incarnation, "inc-2");
        assert!(replacement.visibility_generation > first.visibility_generation);
    }

    #[tokio::test]
    async fn two_live_processes_conflict_and_one_process_exit_restores_the_agent() {
        let (_dir, registry, authority) = fixture();
        let (original, live) = attached_with_liveness("reg-a", "inc-1", "fp-1");
        let first = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("same-profile", "fp-1"),
                original,
            )
            .await
            .unwrap();
        let checked = registry
            .set_checked(&authority, &first.public_id, true)
            .unwrap();
        let duplicate = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("same-profile", "fp-2"),
                attached("reg-b", "inc-2", "fp-2"),
            )
            .await
            .unwrap();
        assert_eq!(duplicate.public_id, first.public_id);
        assert_eq!(duplicate.label, first.label);
        assert_eq!(duplicate.availability, Availability::Conflict);
        assert_eq!(registry.rows(&authority).unwrap().len(), 1);
        assert!(!registry.is_publishable(authority.as_str(), &first.public_id, "inc-1", checked.0));
        assert!(matches!(
            registry.fence(&authority, &first.public_id, "inc-1", checked.0),
            Err(HubError::AgentConflict)
        ));
        live.store(false, std::sync::atomic::Ordering::SeqCst);
        registry
            .resolve_conflict(&authority, &first.public_id)
            .await
            .unwrap();
        let surviving = registry.instance(&authority, &first.public_id).unwrap();
        assert_eq!(surviving.availability, Availability::Online);
        assert_eq!(surviving.incarnation, "inc-2");
        assert!(surviving.checked);
    }

    #[tokio::test]
    async fn agent_is_offline_if_neither_conflicting_incarnation_survives() {
        use std::sync::atomic::Ordering;

        let (_dir, registry, authority) = fixture();
        let (first, alive_a) = attached_with_liveness("run-a", "process-a", "first-port");
        let (second, alive_b) = attached_with_liveness("run-b", "process-b", "second-port");
        let first = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("profile", "first-port"),
                first,
            )
            .await
            .unwrap();
        registry
            .set_checked(&authority, &first.public_id, true)
            .unwrap();
        let conflict = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("profile", "second-port"),
                second,
            )
            .await
            .unwrap();
        assert_eq!(conflict.public_id, first.public_id);
        assert_eq!(conflict.availability, Availability::Conflict);
        let conflict_catalog = registry.checked_snapshot(&authority).unwrap();
        assert_eq!(conflict_catalog.1.len(), 1);
        assert_eq!(conflict_catalog.1[0].availability, Availability::Conflict);

        alive_a.store(false, Ordering::SeqCst);
        alive_b.store(false, Ordering::SeqCst);
        registry
            .resolve_conflict(&authority, &first.public_id)
            .await
            .unwrap();
        let offline = registry.instance(&authority, &first.public_id).unwrap();
        assert_eq!(offline.availability, Availability::Offline);
        assert!(offline.checked);
        assert!(offline.incarnation.is_empty());
        assert_eq!(registry.live_count(), 0);

        let offline_catalog = registry.checked_snapshot(&authority).unwrap();
        assert_eq!(offline_catalog.1.len(), 1);
        assert_eq!(offline_catalog.1[0].availability, Availability::Offline);
        // Core keeps its cached catalog unless the cached generation is
        // strictly newer (`current.visibility_generation >
        // catalog.visibility_generation` in
        // `crates/core/src/api/core/sessions.rs`). Reusing the Conflict
        // generation would let a delayed Conflict catalog overwrite the fresh
        // Offline one.
        assert!(
            offline_catalog.0 > conflict_catalog.0,
            "generation did not advance: delayed Conflict@{} catalog could overwrite fresh Offline@{} catalog",
            conflict_catalog.0,
            offline_catalog.0
        );
    }

    #[tokio::test]
    async fn same_incarnation_reregistration_after_stale_advances_catalog_generation() {
        let (_dir, registry, authority) = fixture();
        let first = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("profile", "first-port"),
                attached("run-a", "inc-1", "first-port"),
            )
            .await
            .unwrap();
        registry
            .set_checked(&authority, &first.public_id, true)
            .unwrap();
        let row = registry.instance_row(&authority, &first.public_id).unwrap();
        // A partial inventory observation marks the checked Agent stale while
        // keeping its current incarnation.
        registry
            .store
            .set_inventory_state(authority.as_str(), &row, Availability::Stale)
            .unwrap();
        let stale_catalog = registry.checked_snapshot(&authority).unwrap();
        assert_eq!(stale_catalog.1.len(), 1);
        assert_eq!(stale_catalog.1[0].availability, Availability::Stale);
        assert_eq!(stale_catalog.1[0].incarnation, "inc-1");

        // Re-registering the same live incarnation restores Online. The
        // incarnation did not change, but the catalog-visible availability did.
        let restored = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("profile", "second-port"),
                attached("run-a", "inc-1", "second-port"),
            )
            .await
            .unwrap();
        assert_eq!(restored.public_id, first.public_id);
        assert_eq!(restored.availability, Availability::Online);
        assert_eq!(restored.incarnation, "inc-1");
        assert!(restored.checked);
        let online_catalog = registry.checked_snapshot(&authority).unwrap();
        assert_eq!(online_catalog.1.len(), 1);
        assert_eq!(online_catalog.1[0].availability, Availability::Online);
        assert!(
            online_catalog.0 > stale_catalog.0,
            "generation did not advance: delayed Stale@{} catalog could overwrite fresh Online@{} catalog",
            stale_catalog.0,
            online_catalog.0
        );
    }

    #[tokio::test]
    async fn stale_discovery_does_not_register_the_wrong_agent_process() {
        let (_dir, registry, authority) = fixture();
        let mut discovered = candidate("durable-profile", "endpoint");
        discovered.instance_id = Some("prior-process".into());
        let result = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &discovered,
                attached("same-profile", "new-process", "endpoint"),
            )
            .await;
        assert!(matches!(result, Err(HubError::StaleTarget)));
        assert!(registry.rows(&authority).unwrap().is_empty());
    }

    #[tokio::test]
    async fn checking_is_authority_scoped() {
        let (_dir, registry, authority) = fixture();
        let instance = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached("reg-a", "inc-1", "fp-1"),
            )
            .await
            .expect("attach");
        let standalone = AuthorityId::parse("standalone:local").expect("authority");
        assert!(registry
            .set_checked(&standalone, &instance.public_id, true)
            .is_err());
    }

    #[tokio::test]
    async fn uncheck_deactivates_membership_and_fences_dispatch() {
        let (_dir, registry, authority) = fixture();
        let instance = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached("reg-a", "inc-1", "fp-1"),
            )
            .await
            .expect("attach");
        let checked = registry
            .set_checked(&authority, &instance.public_id, true)
            .expect("check");
        assert!(registry
            .fence(&authority, &instance.public_id, "inc-1", checked.0)
            .is_ok());
        let unchecked = registry
            .set_checked(&authority, &instance.public_id, false)
            .expect("uncheck");
        assert!(matches!(
            registry.fence(&authority, &instance.public_id, "inc-1", unchecked.0),
            Err(HubError::NotChecked)
        ));
    }

    #[tokio::test]
    async fn mismatched_adapter_identity_is_rejected() {
        let (_dir, registry, authority) = fixture();
        let mut attached = attached("reg-a", "inc-1", "fp-1");
        attached.identity.product_key = "other".into();
        assert!(matches!(
            registry
                .register(
                    &authority,
                    "synthetic",
                    "synthetic",
                    &candidate("reg-a", "fp-1"),
                    attached
                )
                .await,
            Err(HubError::Adapter(_))
        ));
    }

    #[tokio::test]
    async fn missing_registration_identity_is_rejected() {
        let (_dir, registry, authority) = fixture();
        let mut attached = attached("reg-a", "inc-1", "fp-1");
        attached.identity.registration.clear();
        assert!(matches!(
            registry
                .register(
                    &authority,
                    "synthetic",
                    "synthetic",
                    &candidate("reg-a", "fp-1"),
                    attached
                )
                .await,
            Err(HubError::Adapter(_))
        ));
    }

    #[tokio::test]
    async fn different_agent_keys_do_not_merge_even_at_the_same_endpoint() {
        let (_dir, registry, authority) = fixture();
        let first = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached("reg-a", "inc-1", "fp-1"),
            )
            .await
            .expect("first");
        let second = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("reg-b", "fp-1"),
                attached("reg-b", "inc-1", "fp-1"),
            )
            .await
            .expect("second");
        assert_ne!(first.public_id, second.public_id);
        assert_eq!(registry.rows(&authority).expect("rows").len(), 2);
    }

    #[tokio::test]
    async fn fence_rejects_stale_generations_and_offline_instances() {
        let (_dir, registry, authority) = fixture();
        let instance = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached("reg-a", "inc-1", "fp-1"),
            )
            .await
            .expect("attach");
        let generation = registry
            .set_checked(&authority, &instance.public_id, true)
            .expect("check");
        assert!(matches!(
            registry.fence(&authority, &instance.public_id, "inc-1", generation.0 + 1),
            Err(HubError::StaleTarget)
        ));
        registry
            .mark_offline(&authority, &instance.public_id)
            .expect("offline");
        assert!(matches!(
            registry.fence(&authority, &instance.public_id, "inc-1", generation.0),
            Err(HubError::Offline)
        ));
        assert!(registry
            .live(&authority, &instance.public_id)
            .expect("live")
            .is_none());
        assert!(!registry.is_publishable(
            authority.as_str(),
            &instance.public_id,
            "inc-1",
            generation.0
        ));
        assert!(matches!(
            registry.instance(&authority, "missing"),
            Err(HubError::InstanceNotFound)
        ));
    }

    #[tokio::test]
    async fn stored_instance_sorting_is_stable() {
        let (_dir, registry, authority) = fixture();
        registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("reg-b", "fp-b"),
                attached("reg-b", "inc-1", "fp-b"),
            )
            .await
            .expect("b");
        registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("reg-a", "fp-a"),
                attached("reg-a", "inc-1", "fp-a"),
            )
            .await
            .expect("a");
        let rows = registry.checked(&authority).expect("rows");
        assert!(rows.windows(2).all(|pair| pair[0].label <= pair[1].label));
    }

    #[test]
    fn parallel_durable_resolves_enforce_uuid_and_names_within_the_authority() {
        let (dir, registry, authority) = fixture();
        let threads = 6;
        let barrier = std::sync::Barrier::new(threads);
        let names = std::thread::scope(|scope| {
            let tasks = (0..threads)
                .map(|index| {
                    let path = dir.path().join("hub.sqlite");
                    let authority = &authority;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        let store = Store::open(&path).unwrap();
                        let key = if index % 2 == 0 {
                            "profile-a"
                        } else {
                            "profile-b"
                        };
                        let mut candidate = candidate(key, "ephemeral-endpoint");
                        candidate.display_hint = "  studio \t  mac \u{0007}  ".into();
                        barrier.wait();
                        store
                            .resolve_agent(
                                authority.as_str(),
                                "synthetic",
                                &candidate,
                                &attached(
                                    "per-launch-registration",
                                    "process",
                                    "ephemeral-endpoint",
                                ),
                            )
                            .unwrap()
                    })
                })
                .collect::<Vec<_>>();
            tasks
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect::<Vec<_>>()
        });
        for index in 0..2 {
            assert_eq!(names[index].public_id, names[index + 2].public_id);
            assert_eq!(names[index].public_id, names[index + 4].public_id);
            assert_eq!(
                uuid::Uuid::parse_str(&names[index].public_id)
                    .unwrap()
                    .get_version_num(),
                7
            );
        }
        assert_ne!(names[0].public_id, names[1].public_id);
        let mut rows = registry.rows(&authority).unwrap();
        rows.sort_by(|left, right| left.label.cmp(&right.label));
        assert_eq!(rows[0].label, "synthetic · studio mac");
        assert_eq!(rows[1].label, "synthetic · studio mac (2)");
        registry.forget(&authority, &rows[0].public_id).unwrap();
        assert_eq!(registry.rows(&authority).unwrap()[0].label, rows[1].label);
    }

    #[tokio::test]
    async fn restart_and_reenable_reuse_the_same_agent_then_forget_remints() {
        let (dir, registry, authority) = fixture();
        let profile = candidate("profile", "port-1");
        let first = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &profile,
                attached("run-1", "process-1", "port-1"),
            )
            .await
            .unwrap();
        registry
            .set_checked(&authority, &first.public_id, true)
            .unwrap();
        registry
            .set_checked(&authority, &first.public_id, false)
            .unwrap();
        drop(registry);

        let store = Arc::new(Store::open(&dir.path().join("hub.sqlite")).unwrap());
        let registry = Registry::new(store);
        let moved = candidate("profile", "port-2");
        let second = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &moved,
                attached("run-2", "process-2", "port-2"),
            )
            .await
            .unwrap();
        assert_eq!(first.public_id, second.public_id);
        assert_eq!(first.label, second.label);
        registry.forget(&authority, &first.public_id).unwrap();
        let third = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &moved,
                attached("run-2", "process-2", "port-2"),
            )
            .await
            .unwrap();
        assert_ne!(first.public_id, third.public_id);
    }

    #[tokio::test]
    async fn debug_output_omits_registration_and_endpoint() {
        let (_dir, registry, authority) = fixture();
        let instance = registry
            .register(
                &authority,
                "synthetic",
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached("reg-a", "inc-1", "fp-1"),
            )
            .await
            .expect("attach");
        let rendered = format!("{instance:?}");
        assert!(!rendered.contains("reg-a"));
        assert!(!rendered.contains("fp-1"));
        assert!(!format!("{registry:?}").contains("reg-a"));
    }

    #[tokio::test]
    async fn closed_connection_is_not_treated_as_live_and_allows_reattach() {
        let (_dir, registry, authority) = fixture();
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let identity = InstanceIdentity {
            product_key: "synthetic".into(),
            registration: "reg-closed".into(),
            incarnation: "inc-same".into(),
            label: "Instance".into(),
            store: StoreKind::Isolated,
        };
        let capabilities: CapabilitySet = [OperationKind::ListSessions, OperationKind::Watch]
            .into_iter()
            .collect();
        let first_attached = AttachedInstance {
            identity: identity.clone(),
            capabilities: capabilities.clone(),
            features: Default::default(),
            connection: Arc::new(FakeConnection {
                identity: identity.clone(),
                capabilities: capabilities.clone(),
                live: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                closed: closed.clone(),
                shutdown_called: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }),
        };
        let mut cand = candidate("reg-closed", "fp-closed");
        cand.instance_id = Some("inc-same".into());
        let row = registry
            .register(&authority, "synthetic", "synthetic", &cand, first_attached)
            .await
            .expect("initial attach");
        registry
            .set_checked(&authority, &row.public_id, true)
            .expect("check");
        let checked = registry.instance(&authority, &row.public_id).unwrap();

        assert!(registry.has_incarnation(&authority, &row.public_id, &cand));
        assert!(registry
            .fence(
                &authority,
                &row.public_id,
                "inc-same",
                checked.visibility_generation.0
            )
            .is_ok());

        // When the underlying transport dies, the same incarnation must stop
        // matching so the supervisor reattaches and callers observe Offline.
        closed.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            !registry.has_incarnation(&authority, &row.public_id, &cand),
            "a closed connection must not satisfy has_incarnation"
        );
        assert!(matches!(
            registry.fence(
                &authority,
                &row.public_id,
                "inc-same",
                checked.visibility_generation.0
            ),
            Err(HubError::Offline)
        ));
        assert!(registry.live(&authority, &row.public_id).unwrap().is_none());

        // Reattaching the same incarnation with a fresh open connection heals it.
        let replacement = attached("reg-closed", "inc-same", "fp-closed");
        registry
            .register(&authority, "synthetic", "synthetic", &cand, replacement)
            .await
            .expect("reattach");
        assert!(registry.has_incarnation(&authority, &row.public_id, &cand));
        assert!(registry
            .fence(
                &authority,
                &row.public_id,
                "inc-same",
                checked.visibility_generation.0
            )
            .is_ok());
    }

    #[tokio::test]
    async fn registry_shutdown_is_awaited_on_replacement_and_clear() {
        let (_dir, registry, authority) = fixture();
        let mut cand = candidate("reg-sd", "fp-sd");
        cand.instance_id = Some("inc-sd".into());

        let first_shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let first_identity = InstanceIdentity {
            product_key: "synthetic".into(),
            registration: "reg-sd".into(),
            incarnation: "inc-sd".into(),
            label: "Synthetic".into(),
            store: StoreKind::Isolated,
        };
        let first = AttachedInstance {
            identity: first_identity.clone(),
            capabilities: CapabilitySet::new(),
            features: Default::default(),
            connection: Arc::new(FakeConnection {
                identity: first_identity,
                capabilities: CapabilitySet::new(),
                live: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                shutdown_called: Arc::clone(&first_shutdown),
            }),
        };
        registry
            .register(&authority, "synthetic", "synthetic", &cand, first)
            .await
            .expect("register first");
        assert!(!first_shutdown.load(std::sync::atomic::Ordering::SeqCst));

        let second_shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let second_identity = InstanceIdentity {
            product_key: "synthetic".into(),
            registration: "reg-sd".into(),
            incarnation: "inc-sd".into(),
            label: "Synthetic".into(),
            store: StoreKind::Isolated,
        };
        let second = AttachedInstance {
            identity: second_identity.clone(),
            capabilities: CapabilitySet::new(),
            features: Default::default(),
            connection: Arc::new(FakeConnection {
                identity: second_identity,
                capabilities: CapabilitySet::new(),
                live: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                shutdown_called: Arc::clone(&second_shutdown),
            }),
        };
        registry
            .register(&authority, "synthetic", "synthetic", &cand, second)
            .await
            .expect("replace with second");
        assert!(
            first_shutdown.load(std::sync::atomic::Ordering::SeqCst),
            "replaced connection must have shutdown().await invoked"
        );
        assert!(!second_shutdown.load(std::sync::atomic::Ordering::SeqCst));

        registry.clear_live_and_shutdown().await;
        assert!(
            second_shutdown.load(std::sync::atomic::Ordering::SeqCst),
            "clear_live_and_shutdown must await shutdown() on live connections"
        );
    }
}
