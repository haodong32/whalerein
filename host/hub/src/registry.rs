//! Durable instance registration, runtime incarnation and attachment registry.
//!
//! A registration is the durable identity of an enrolled source. An
//! incarnation is one verified live runtime below it. Attaching always goes
//! through the adapter, then this registry decides whether the attachment
//! proves continuity with a stored registration or must appear as a fresh,
//! unchecked instance.
//!
//! Registrations are authority-scoped. Unchecking advances the visibility
//! generation, retires pending approvals, deactivates session aliases and
//! fences further disclosure. Already dispatched effects stay in the journal.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use sha2::{Digest, Sha256};

use crate::adapter::{AttachedInstance, DiscoveryCandidate};
use crate::error::{HubError, HubResult};
use crate::store::{Availability, InstanceRow, Store};
use crate::types::AuthorityId;
use crate::types::{CapabilitySet, StoreKind, VisibilityGeneration};
use crate::util::{now_unix_ms, random_hex};

const REPLACEMENT_DOMAIN: &str = "whalerein/hub/instance/v1";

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

struct LiveEntry {
    attached: Arc<AttachedInstance>,
}

/// Registry of durable registrations and live attachments.
pub struct Registry {
    store: Arc<Store>,
    live: Mutex<HashMap<String, LiveEntry>>,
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
        }
    }

    fn live_guard(&self) -> MutexGuard<'_, HashMap<String, LiveEntry>> {
        self.live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Register one verified attachment.
    ///
    /// * The same runtime reached through two local frontends deduplicates to
    ///   one instance.
    /// * A new incarnation below the same registration and endpoint proves
    ///   continuity: aliases survive, pending approvals retire, the visibility
    ///   generation advances and inventory is deactivated until refreshed.
    /// * A changed endpoint below the same registration key is *not* proof:
    ///   it becomes a new, unchecked registration and never overwrites the old
    ///   one.
    pub fn register(
        &self,
        authority: &AuthorityId,
        product_key: &str,
        candidate: &DiscoveryCandidate,
        attached: AttachedInstance,
    ) -> HubResult<RegisteredInstance> {
        let identity = attached.identity.clone();
        if identity.product_key != product_key {
            return Err(HubError::Adapter(
                "adapter attached an identity for a different product".into(),
            ));
        }
        if identity.registration.is_empty() {
            return Err(HubError::Adapter(
                "adapter attached an identity without a registration".into(),
            ));
        }
        let fingerprint = &candidate.endpoint.fingerprint;
        let authority_str = authority.as_str();

        // The same verified runtime may be presented by another local frontend
        // under a different registration key. It is still one instance.
        if let Some(existing) =
            self.store
                .instance_by_endpoint(authority_str, product_key, fingerprint)?
        {
            if existing.registration == identity.registration {
                return self.refresh_or_reincarnate(
                    authority_str,
                    existing,
                    &identity,
                    &attached,
                    fingerprint,
                );
            }
            let same_incarnation = existing.incarnation == identity.incarnation;
            return Ok(self.store_instance(&existing, attached, same_incarnation));
        }

        if let Some(existing) = self
            .store
            .instance_by_registration(authority_str, &candidate.registration_key)?
        {
            if existing.endpoint_fingerprint == *fingerprint && existing.product_key == product_key
            {
                return self.refresh_or_reincarnate(
                    authority_str,
                    existing,
                    &identity,
                    &attached,
                    fingerprint,
                );
            }

            // Same registration key but a different endpoint/product cannot
            // prove continuity: enroll a new unchecked instance.
            let registration = replacement_registration(&candidate.registration_key, fingerprint);
            let public_id = random_hex(16);
            self.store.insert_instance(
                authority_str,
                &crate::types::InstanceIdentity {
                    registration,
                    ..identity.clone()
                },
                &public_id,
                fingerprint,
                &attached.capabilities,
                Availability::Online,
                now_unix_ms(),
            )?;
            let row = self
                .store
                .instance_by_public(authority_str, &public_id)?
                .ok_or(HubError::InstanceNotFound)?;
            return Ok(self.store_instance(&row, attached, true));
        }

        let public_id = random_hex(16);
        self.store.insert_instance(
            authority_str,
            &identity,
            &public_id,
            fingerprint,
            &attached.capabilities,
            Availability::Online,
            now_unix_ms(),
        )?;
        let row = self
            .store
            .instance_by_public(authority_str, &public_id)?
            .ok_or(HubError::InstanceNotFound)?;
        Ok(self.store_instance(&row, attached, true))
    }

    fn refresh_or_reincarnate(
        &self,
        authority: &str,
        existing: InstanceRow,
        identity: &crate::types::InstanceIdentity,
        attached: &AttachedInstance,
        fingerprint: &str,
    ) -> HubResult<RegisteredInstance> {
        if existing.incarnation == identity.incarnation {
            self.store.update_instance_metadata(
                authority,
                &existing.public_id,
                &identity.label,
                &attached.capabilities,
                Availability::Online,
                now_unix_ms(),
            )?;
            let refreshed = self
                .store
                .instance_by_public(authority, &existing.public_id)?
                .ok_or(HubError::InstanceNotFound)?;
            return Ok(self.store_instance(
                &refreshed,
                AttachedInstance {
                    identity: identity.clone(),
                    capabilities: attached.capabilities.clone(),
                    features: attached.features,
                    connection: attached.connection.clone(),
                },
                true,
            ));
        }

        let generation = self
            .store
            .bump_instance_generation(authority, &existing.public_id)?;
        self.store
            .retire_approvals(authority, &existing.registration)?;
        self.store
            .retire_questions(authority, &existing.registration)?;
        self.store
            .deactivate_sessions(authority, &existing.registration)?;
        self.store.update_instance_incarnation(
            authority,
            &existing.public_id,
            identity,
            fingerprint,
            &attached.capabilities,
            Availability::Online,
            generation,
            now_unix_ms(),
        )?;
        let refreshed = self
            .store
            .instance_by_public(authority, &existing.public_id)?
            .ok_or(HubError::InstanceNotFound)?;
        Ok(self.store_instance(
            &refreshed,
            AttachedInstance {
                identity: identity.clone(),
                capabilities: attached.capabilities.clone(),
                features: attached.features,
                connection: attached.connection.clone(),
            },
            true,
        ))
    }

    fn store_instance(
        &self,
        row: &InstanceRow,
        attached: AttachedInstance,
        replace: bool,
    ) -> RegisteredInstance {
        let record = RegisteredInstance::from_row(row);
        let mut guard = self.live_guard();
        if replace {
            guard.insert(
                record.public_id.clone(),
                LiveEntry {
                    attached: Arc::new(attached),
                },
            );
        } else {
            guard.entry(record.public_id.clone()).or_insert(LiveEntry {
                attached: Arc::new(attached),
            });
        }
        record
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
        if row.visibility_generation != generation || row.incarnation != incarnation {
            return Err(HubError::StaleTarget);
        }
        let guard = self.live_guard();
        match guard.get(public_id) {
            Some(entry) if entry.attached.identity.incarnation == incarnation => {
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
        let guard = self.live_guard();
        Ok(guard
            .get(public_id)
            .filter(|entry| entry.attached.identity.incarnation == row.incarnation)
            .map(|entry| entry.attached.clone()))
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
            && row.availability != Availability::Offline
            && row.visibility_generation == generation
            && row.incarnation == incarnation
    }

    /// A live instance became unreachable. Membership stays visible but stale.
    pub fn mark_offline(&self, authority: &AuthorityId, public_id: &str) -> HubResult<()> {
        let row = self.instance_row(authority, public_id)?;
        self.live_guard().remove(public_id);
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

    /// Mark an instance stale (e.g. an incomplete inventory refresh).
    pub fn mark_stale(&self, authority: &AuthorityId, public_id: &str) -> HubResult<()> {
        let row = self.instance_row(authority, public_id)?;
        self.store.set_instance_availability(
            authority.as_str(),
            public_id,
            Availability::Stale,
            now_unix_ms(),
        )?;
        self.store
            .mark_sessions_stale(authority.as_str(), &row.registration)?;
        Ok(())
    }

    /// Forget all live handles, e.g. when the authority changes or the Hub quits.
    pub fn clear_live(&self) {
        self.live_guard().clear();
    }

    /// Mark every stored instance offline, e.g. after a Hub restart.
    pub fn mark_all_offline(&self, authority: &AuthorityId) -> HubResult<()> {
        self.live_guard().clear();
        self.store
            .set_all_offline(authority.as_str(), now_unix_ms())?;
        Ok(())
    }

    /// Number of live attachments, for tests and diagnostics.
    pub fn live_count(&self) -> usize {
        self.live_guard().len()
    }
}

fn replacement_registration(registration: &str, fingerprint: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(REPLACEMENT_DOMAIN.as_bytes());
    hasher.update([0u8]);
    hasher.update(registration.as_bytes());
    hasher.update([0u8]);
    hasher.update(fingerprint.as_bytes());
    let digest = hasher.finalize();
    format!("{registration}#replacement-{}", hex::encode(&digest[..8]))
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
    }

    #[async_trait]
    impl AgentConnection for FakeConnection {
        fn identity(&self) -> &InstanceIdentity {
            &self.identity
        }
        fn capabilities(&self) -> &CapabilitySet {
            &self.capabilities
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
            Ok(ModelCatalog { models: Vec::new() })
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

    fn candidate(registration: &str, fingerprint: &str) -> DiscoveryCandidate {
        DiscoveryCandidate {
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
        let connection = FakeConnection {
            identity: identity.clone(),
            capabilities: capabilities.clone(),
        };
        let _ = fingerprint;
        AttachedInstance {
            identity,
            capabilities,
            features: Default::default(),
            connection: Arc::new(connection),
        }
    }

    #[test]
    fn same_runtime_from_two_frontends_is_one_instance() {
        let (_dir, registry, authority) = fixture();
        let first = registry
            .register(
                &authority,
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached("reg-a", "inc-1", "fp-1"),
            )
            .expect("first");
        let second = registry
            .register(
                &authority,
                "synthetic",
                &candidate("reg-b", "fp-1"),
                attached("reg-b", "inc-2", "fp-1"),
            )
            .expect("second");
        assert_eq!(first.public_id, second.public_id);
        assert_eq!(registry.live_count(), 1);
    }

    #[test]
    fn new_incarnation_retires_aliases_and_advances_generation() {
        let (_dir, registry, authority) = fixture();
        let first = registry
            .register(
                &authority,
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached("reg-a", "inc-1", "fp-1"),
            )
            .expect("first");
        registry
            .set_checked(&authority, &first.public_id, true)
            .expect("check");
        let generation = first.visibility_generation;
        let second = registry
            .register(
                &authority,
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached("reg-a", "inc-2", "fp-1"),
            )
            .expect("second");
        assert_eq!(second.public_id, first.public_id);
        assert!(second.visibility_generation > generation);
        assert!(second.checked);
    }

    #[test]
    fn changed_endpoint_under_same_registration_is_a_new_unchecked_instance() {
        let (_dir, registry, authority) = fixture();
        let first = registry
            .register(
                &authority,
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached("reg-a", "inc-1", "fp-1"),
            )
            .expect("first");
        registry
            .set_checked(&authority, &first.public_id, true)
            .expect("check");
        let replacement = registry
            .register(
                &authority,
                "synthetic",
                &candidate("reg-a", "fp-2"),
                attached("reg-a", "inc-2", "fp-2"),
            )
            .expect("replacement");
        assert_ne!(replacement.public_id, first.public_id);
        assert!(!replacement.checked);
        assert!(
            registry
                .instance(&authority, &first.public_id)
                .expect("old")
                .checked
        );
    }

    #[test]
    fn checking_is_authority_scoped() {
        let (_dir, registry, authority) = fixture();
        let instance = registry
            .register(
                &authority,
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached("reg-a", "inc-1", "fp-1"),
            )
            .expect("attach");
        let standalone = AuthorityId::parse("standalone:local").expect("authority");
        assert!(registry
            .set_checked(&standalone, &instance.public_id, true)
            .is_err());
    }

    #[test]
    fn uncheck_deactivates_membership_and_fences_dispatch() {
        let (_dir, registry, authority) = fixture();
        let instance = registry
            .register(
                &authority,
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached("reg-a", "inc-1", "fp-1"),
            )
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

    #[test]
    fn mismatched_adapter_identity_is_rejected() {
        let (_dir, registry, authority) = fixture();
        let mut attached = attached("reg-a", "inc-1", "fp-1");
        attached.identity.product_key = "other".into();
        assert!(matches!(
            registry.register(
                &authority,
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached
            ),
            Err(HubError::Adapter(_))
        ));
    }

    #[test]
    fn missing_registration_identity_is_rejected() {
        let (_dir, registry, authority) = fixture();
        let mut attached = attached("reg-a", "inc-1", "fp-1");
        attached.identity.registration.clear();
        assert!(matches!(
            registry.register(
                &authority,
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached
            ),
            Err(HubError::Adapter(_))
        ));
    }

    #[test]
    fn the_same_runtime_under_a_second_registration_deduplicates_to_one_row() {
        let (_dir, registry, authority) = fixture();
        let first = registry
            .register(
                &authority,
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached("reg-a", "inc-1", "fp-1"),
            )
            .expect("first");
        let second = registry
            .register(
                &authority,
                "synthetic",
                &candidate("reg-b", "fp-1"),
                attached("reg-b", "inc-1", "fp-1"),
            )
            .expect("second");
        assert_eq!(first.public_id, second.public_id);
        assert_eq!(registry.rows(&authority).expect("rows").len(), 1);
    }

    #[test]
    fn fence_rejects_stale_generations_and_offline_instances() {
        let (_dir, registry, authority) = fixture();
        let instance = registry
            .register(
                &authority,
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached("reg-a", "inc-1", "fp-1"),
            )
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

    #[test]
    fn stored_instance_sorting_is_stable() {
        let (_dir, registry, authority) = fixture();
        registry
            .register(
                &authority,
                "synthetic",
                &candidate("reg-b", "fp-b"),
                attached("reg-b", "inc-1", "fp-b"),
            )
            .expect("b");
        registry
            .register(
                &authority,
                "synthetic",
                &candidate("reg-a", "fp-a"),
                attached("reg-a", "inc-1", "fp-a"),
            )
            .expect("a");
        let rows = registry.checked(&authority).expect("rows");
        assert!(rows.windows(2).all(|pair| pair[0].label <= pair[1].label));
    }

    #[test]
    fn debug_output_omits_registration_and_endpoint() {
        let (_dir, registry, authority) = fixture();
        let instance = registry
            .register(
                &authority,
                "synthetic",
                &candidate("reg-a", "fp-1"),
                attached("reg-a", "inc-1", "fp-1"),
            )
            .expect("attach");
        let rendered = format!("{instance:?}");
        assert!(!rendered.contains("reg-a"));
        assert!(!rendered.contains("fp-1"));
        assert!(!format!("{registry:?}").contains("reg-a"));
    }
}
