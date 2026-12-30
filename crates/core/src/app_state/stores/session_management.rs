//! Session-management store: model catalog, effective model badge, create/fork.

use std::collections::HashMap;

use crate::api::{
    CommandHandle, ForkOutcome, LifecycleReceipt, ModelCatalog, ModelChoice, ModelSelectionReceipt,
    OnlineStatus, SessionModel,
};

use crate::app_state::error::AppError;
use crate::app_state::policy::{
    catalog_view, effective_model_view, is_choice_contained, picker_view,
};
use crate::app_state::snapshot::{
    AppRetainedMutation, AppSessionAgent, AppSessionDetail, AppSessionDisplay,
    AppSessionInspection, CreateSessionView, EffectiveModelView, ForkSessionView, LoadStatus,
    ModelBadgeState, ModelSelectionView, MutationStatus, RetainedMutationKind,
    SessionManagementSnapshot, SessionRef,
};
use crate::app_state::stores::conversation::command_view;
use crate::app_state::stores::op_fence::{OpFence, OpToken};

fn model_badge_state(
    effective: Option<&EffectiveModelView>,
    session_model_status: LoadStatus,
    catalog_status: LoadStatus,
    catalog_error: Option<&AppError>,
) -> ModelBadgeState {
    if effective.is_some() {
        return ModelBadgeState::Known;
    }
    if session_model_status == LoadStatus::Failed || catalog_error.is_some() {
        return ModelBadgeState::Failed;
    }
    if session_model_status == LoadStatus::Ready && catalog_status != LoadStatus::Loading {
        return ModelBadgeState::Unselected;
    }
    ModelBadgeState::Loading
}

/// The scope a management projection belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Scope {
    host_id: String,
    session_id: String,
}

impl Scope {
    fn matches(&self, host_id: &str, session_id: &str) -> bool {
        self.host_id == host_id && self.session_id == session_id
    }

    fn ref_of(&self) -> Option<SessionRef> {
        if self.session_id.is_empty() {
            None
        } else {
            Some(SessionRef::new(
                self.host_id.clone(),
                self.session_id.clone(),
            ))
        }
    }
}

#[derive(Default)]
pub(crate) struct SessionManagementStore {
    revision: u64,
    scope: Scope,
    catalog: Option<ModelCatalog>,
    catalog_fence: OpFence,
    catalog_status: LoadStatus,
    catalog_error: Option<AppError>,
    session_model: Option<SessionModel>,
    session_model_fence: OpFence,
    session_model_status: LoadStatus,
    session_model_error: Option<AppError>,
    stale: bool,
    selection: ModelSelectionView,
    selection_fence: OpFence,
    create: CreateSessionView,
    create_fence: OpFence,
    create_host_id: String,
    /// The create currently allowed to project/retain a completion: its
    /// operation token and the Host captured when it began. A newer create
    /// supersedes it; a scope change does not.
    create_pending: Option<(OpToken, String)>,
    fork: ForkSessionView,
    fork_fence: OpFence,
    fork_host_id: String,
    /// The fork currently allowed to project/retain a completion.
    fork_pending: Option<(OpToken, String)>,
    /// Last confirmed create/fork, kept outside the inspected scope.
    retained_mutation: Option<AppRetainedMutation>,
    /// Details are an inspection read: the target is the inspected session,
    /// not the active conversation scope.
    details: Option<AppSessionDetail>,
    details_fence: OpFence,
    details_status: LoadStatus,
    details_error: Option<AppError>,
    /// Independently keyed model inspection slot for a session that is not the
    /// active open conversation.
    inspection_target: Option<SessionRef>,
    inspection_catalog: Option<ModelCatalog>,
    inspection_catalog_fence: OpFence,
    inspection_catalog_status: LoadStatus,
    inspection_catalog_error: Option<AppError>,
    inspection_stale: bool,
    inspection_model: Option<SessionModel>,
    inspection_model_fence: OpFence,
    inspection_model_status: LoadStatus,
    inspection_model_error: Option<AppError>,
    inspection_selection: ModelSelectionView,
    inspection_selection_fence: OpFence,
    /// Complete display projection for the inspected session page. Refreshed by
    /// [`crate::app_state::stores::AppState::reconcile_inspection_display`].
    inspection_display: AppSessionDisplay,
    agents: Vec<AppSessionAgent>,
    agents_host_id: String,
    agents_fence: OpFence,
    agents_status: LoadStatus,
    agents_error: Option<AppError>,
    support_fence: OpFence,
    create_supported: bool,
    create_supported_known: bool,
    create_supported_error: Option<AppError>,
    cached_catalogs: HashMap<(String, String), ModelCatalog>,
    cached_agent_catalogs: HashMap<(String, String), ModelCatalog>,
    session_agents: HashMap<(String, String), String>,
    cached_session_models: HashMap<(String, String), SessionModel>,
}

impl SessionManagementStore {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    fn bump(&mut self) {
        self.revision += 1;
    }

    pub(crate) fn record_session_agent(&mut self, host_id: &str, session_id: &str, agent_id: &str) {
        if host_id.is_empty() || session_id.is_empty() || agent_id.is_empty() {
            return;
        }
        let key = (host_id.to_owned(), session_id.to_owned());
        match self.session_agents.insert(key, agent_id.to_owned()) {
            Some(previous) if previous != agent_id => {
                self.invalidate_agent_change(host_id, session_id, agent_id);
                self.bump();
            }
            _ => {}
        }
    }

    /// A session's Agent changed: drop per-session catalog/model entries and
    /// any projection bound to the old Agent, then restore the new Agent's
    /// shared catalog when it is already cached. The shared Agent catalog is
    /// kept so other sessions of the old Agent continue to reuse it.
    fn invalidate_agent_change(&mut self, host_id: &str, session_id: &str, agent_id: &str) {
        let key = (host_id.to_owned(), session_id.to_owned());
        self.cached_catalogs.remove(&key);
        self.cached_session_models.remove(&key);
        let replacement = self
            .cached_agent_catalogs
            .get(&(host_id.to_owned(), agent_id.to_owned()))
            .cloned();
        self.refresh_agent_bound_projections(host_id, session_id, replacement);
    }

    /// Forget a session's Agent mapping after an authoritative cache lookup
    /// reports it unmapped/deleted. Drops per-session catalog/model entries and
    /// invalidates any matching active/inspection projections so a late result
    /// from the old mapping cannot render or apply.
    pub(crate) fn forget_session_agent(&mut self, host_id: &str, session_id: &str) -> bool {
        if host_id.is_empty() || session_id.is_empty() {
            return false;
        }
        let key = (host_id.to_owned(), session_id.to_owned());
        let mut changed = self.session_agents.remove(&key).is_some();
        changed |= self.cached_catalogs.remove(&key).is_some();
        changed |= self.cached_session_models.remove(&key).is_some();
        changed |= self.refresh_agent_bound_projections(host_id, session_id, None);
        if changed {
            self.bump();
        }
        changed
    }

    fn refresh_agent_bound_projections(
        &mut self,
        host_id: &str,
        session_id: &str,
        replacement: Option<ModelCatalog>,
    ) -> bool {
        let mut changed = false;
        if self.scope.matches(host_id, session_id) {
            self.catalog_fence.invalidate();
            self.catalog = replacement.clone();
            self.catalog_status = if self.catalog.is_some() {
                LoadStatus::Ready
            } else {
                LoadStatus::Idle
            };
            self.catalog_error = None;
            self.stale = false;
            self.session_model_fence.invalidate();
            self.session_model = None;
            self.session_model_status = LoadStatus::Idle;
            self.session_model_error = None;
            self.selection_fence.invalidate();
            self.selection = ModelSelectionView::default();
            changed = true;
        }
        if self
            .inspection_target
            .as_ref()
            .is_some_and(|target| target.host_id == host_id && target.session_id == session_id)
        {
            self.inspection_catalog_fence.invalidate();
            self.inspection_catalog = replacement;
            self.inspection_catalog_status = if self.inspection_catalog.is_some() {
                LoadStatus::Ready
            } else {
                LoadStatus::Idle
            };
            self.inspection_catalog_error = None;
            self.inspection_stale = false;
            self.inspection_model_fence.invalidate();
            self.inspection_model = None;
            self.inspection_model_status = LoadStatus::Idle;
            self.inspection_model_error = None;
            self.inspection_selection_fence.invalidate();
            self.inspection_selection = ModelSelectionView::default();
            changed = true;
        }
        changed
    }

    pub(crate) fn agent_id_for(&self, host_id: &str, session_id: &str) -> Option<String> {
        self.session_agents
            .get(&(host_id.to_owned(), session_id.to_owned()))
            .cloned()
    }

    /// Whether the active/inspection projection for this session still needs
    /// its Agent-scoped cached catalog, even when another session already
    /// hydrated the same Agent's shared catalog.
    pub(crate) fn needs_catalog_seed(&self, host_id: &str, session_id: &str) -> bool {
        if !self.has_catalog_for(host_id, session_id) {
            return true;
        }
        if self.scope.matches(host_id, session_id) {
            return self.catalog.is_none();
        }
        self.inspection_target
            .as_ref()
            .is_some_and(|target| target.host_id == host_id && target.session_id == session_id)
            && self.inspection_catalog.is_none()
    }

    pub(crate) fn has_catalog_for(&self, host_id: &str, session_id: &str) -> bool {
        self.lookup_cached_catalog(host_id, session_id).is_some()
    }

    fn lookup_cached_catalog(&self, host_id: &str, session_id: &str) -> Option<ModelCatalog> {
        let session_key = (host_id.to_owned(), session_id.to_owned());
        if let Some(catalog) = self.cached_catalogs.get(&session_key) {
            return Some(catalog.clone());
        }
        self.session_agents
            .get(&session_key)
            .and_then(|agent_id| {
                self.cached_agent_catalogs
                    .get(&(host_id.to_owned(), agent_id.clone()))
            })
            .cloned()
    }

    fn cache_catalog_for(&mut self, host_id: &str, session_id: &str, catalog: &ModelCatalog) {
        let session_key = (host_id.to_owned(), session_id.to_owned());
        self.cached_catalogs
            .insert(session_key.clone(), catalog.clone());
        if let Some(agent_id) = self.session_agents.get(&session_key).cloned() {
            self.cached_agent_catalogs
                .insert((host_id.to_owned(), agent_id), catalog.clone());
        }
    }

    /// Hydrate an Agent-scoped catalog from persistent cache without
    /// overwriting an already-loaded live catalog.
    pub(crate) fn seed_agent_catalog(
        &mut self,
        host_id: &str,
        agent_id: &str,
        catalog: ModelCatalog,
    ) {
        if host_id.is_empty() || agent_id.is_empty() {
            return;
        }
        let key = (host_id.to_owned(), agent_id.to_owned());
        self.cached_agent_catalogs
            .entry(key)
            .or_insert_with(|| catalog.clone());
        let mut changed = false;
        if self.catalog.is_none()
            && self.scope.host_id == host_id
            && self
                .agent_id_for(host_id, &self.scope.session_id)
                .as_deref()
                == Some(agent_id)
        {
            self.catalog = Some(catalog.clone());
            if self.catalog_status == LoadStatus::Idle {
                self.catalog_status = LoadStatus::Ready;
            }
            changed = true;
        }
        if self.inspection_catalog.is_none() {
            if let Some(target) = &self.inspection_target {
                if target.host_id == host_id
                    && self.agent_id_for(host_id, &target.session_id).as_deref() == Some(agent_id)
                {
                    self.inspection_catalog = Some(catalog);
                    if self.inspection_catalog_status == LoadStatus::Idle {
                        self.inspection_catalog_status = LoadStatus::Ready;
                    }
                    changed = true;
                }
            }
        }
        if changed {
            self.bump();
        }
    }

    /// Drop every identity-scoped projection and invalidate all in-flight
    /// reads so a result from the previous account cannot repopulate the
    /// session-management surface after forget or revoke.
    pub(crate) fn reset_identity(&mut self) {
        self.catalog_fence.invalidate();
        self.session_model_fence.invalidate();
        self.selection_fence.invalidate();
        self.create_fence.invalidate();
        self.fork_fence.invalidate();
        self.details_fence.invalidate();
        self.inspection_catalog_fence.invalidate();
        self.inspection_model_fence.invalidate();
        self.inspection_selection_fence.invalidate();
        self.agents_fence.invalidate();
        self.support_fence.invalidate();
        self.scope = Scope::default();
        self.inspection_target = None;
        self.inspection_display = AppSessionDisplay::default();
        self.inspection_catalog = None;
        self.inspection_catalog_status = LoadStatus::Idle;
        self.inspection_catalog_error = None;
        self.inspection_stale = false;
        self.inspection_model = None;
        self.inspection_model_status = LoadStatus::Idle;
        self.inspection_model_error = None;
        self.inspection_selection = ModelSelectionView::default();
        self.catalog = None;
        self.catalog_status = LoadStatus::Idle;
        self.catalog_error = None;
        self.session_model = None;
        self.session_model_status = LoadStatus::Idle;
        self.session_model_error = None;
        self.stale = false;
        self.selection = ModelSelectionView::default();
        self.create = CreateSessionView::default();
        self.fork = ForkSessionView::default();
        self.create_pending = None;
        self.fork_pending = None;
        self.retained_mutation = None;
        self.details = None;
        self.details_status = LoadStatus::Idle;
        self.details_error = None;
        self.agents.clear();
        self.agents_host_id.clear();
        self.agents_status = LoadStatus::Idle;
        self.agents_error = None;
        self.create_supported = false;
        self.create_supported_known = false;
        self.create_supported_error = None;
        self.cached_catalogs.clear();
        self.cached_agent_catalogs.clear();
        self.session_agents.clear();
        self.cached_session_models.clear();
        self.bump();
    }

    /// Clear cached and active management projections for Hosts removed by a
    /// Cloud account change while leaving locally paired Hosts untouched.
    pub(crate) fn clear_hosts(&mut self, removed_hosts: &[String]) {
        if removed_hosts.is_empty() {
            return;
        }
        let mut changed = false;
        let catalogs_before = self.cached_catalogs.len();
        self.cached_catalogs
            .retain(|(host_id, _), _| !removed_hosts.iter().any(|host| host == host_id));
        if self.cached_catalogs.len() != catalogs_before {
            changed = true;
        }
        let agent_catalogs_before = self.cached_agent_catalogs.len();
        self.cached_agent_catalogs
            .retain(|(host_id, _), _| !removed_hosts.iter().any(|host| host == host_id));
        if self.cached_agent_catalogs.len() != agent_catalogs_before {
            changed = true;
        }
        let session_agents_before = self.session_agents.len();
        self.session_agents
            .retain(|(host_id, _), _| !removed_hosts.iter().any(|host| host == host_id));
        if self.session_agents.len() != session_agents_before {
            changed = true;
        }
        let models_before = self.cached_session_models.len();
        self.cached_session_models
            .retain(|(host_id, _), _| !removed_hosts.iter().any(|host| host == host_id));
        if self.cached_session_models.len() != models_before {
            changed = true;
        }
        if !self.scope.host_id.is_empty()
            && removed_hosts.iter().any(|host| host == &self.scope.host_id)
        {
            self.catalog_fence.invalidate();
            self.session_model_fence.invalidate();
            self.selection_fence.invalidate();
            self.create_fence.invalidate();
            self.fork_fence.invalidate();
            self.scope = Scope::default();
            self.catalog = None;
            self.catalog_status = LoadStatus::Idle;
            self.catalog_error = None;
            self.session_model = None;
            self.session_model_status = LoadStatus::Idle;
            self.session_model_error = None;
            self.stale = false;
            self.selection = ModelSelectionView::default();
            self.create = CreateSessionView::default();
            self.fork = ForkSessionView::default();
            self.create_pending = None;
            self.fork_pending = None;
            changed = true;
        }
        if self
            .inspection_target
            .as_ref()
            .is_some_and(|target| removed_hosts.iter().any(|host| host == &target.host_id))
        {
            self.details_fence.invalidate();
            self.inspection_catalog_fence.invalidate();
            self.inspection_model_fence.invalidate();
            self.inspection_selection_fence.invalidate();
            self.inspection_target = None;
            self.inspection_display = AppSessionDisplay::default();
            self.inspection_catalog = None;
            self.inspection_catalog_status = LoadStatus::Idle;
            self.inspection_catalog_error = None;
            self.inspection_stale = false;
            self.inspection_model = None;
            self.inspection_model_status = LoadStatus::Idle;
            self.inspection_model_error = None;
            self.inspection_selection = ModelSelectionView::default();
            self.details = None;
            self.details_status = LoadStatus::Idle;
            self.details_error = None;
            changed = true;
        }
        if self
            .retained_mutation
            .as_ref()
            .is_some_and(|retained| removed_hosts.iter().any(|host| host == &retained.host_id))
        {
            self.retained_mutation = None;
            changed = true;
        }
        if self
            .create_pending
            .as_ref()
            .is_some_and(|(_, host_id)| removed_hosts.iter().any(|host| host == host_id))
        {
            self.create_pending = None;
            self.create_fence.invalidate();
            self.create = CreateSessionView::default();
            changed = true;
        }
        if self
            .fork_pending
            .as_ref()
            .is_some_and(|(_, host_id)| removed_hosts.iter().any(|host| host == host_id))
        {
            self.fork_pending = None;
            self.fork_fence.invalidate();
            self.fork = ForkSessionView::default();
            changed = true;
        }
        if !self.agents_host_id.is_empty()
            && removed_hosts
                .iter()
                .any(|host| host == &self.agents_host_id)
        {
            self.agents_fence.invalidate();
            self.support_fence.invalidate();
            self.agents.clear();
            self.agents_host_id.clear();
            self.agents_status = LoadStatus::Idle;
            self.agents_error = None;
            self.create_supported = false;
            self.create_supported_known = false;
            self.create_supported_error = None;
            changed = true;
        }
        if changed {
            self.bump();
        }
    }

    pub(crate) fn snapshot(&self) -> SessionManagementSnapshot {
        let catalog = self.catalog.as_ref().map(catalog_view);
        let picker = self
            .catalog
            .as_ref()
            .map(|catalog| picker_view(catalog, self.session_model.as_ref(), self.stale));
        let effective_model = picker
            .as_ref()
            .and_then(|picker| picker.effective.clone())
            .or_else(|| effective_model_view(None, self.session_model.as_ref()));
        let model_badge_state = model_badge_state(
            effective_model.as_ref(),
            self.session_model_status,
            self.catalog_status,
            self.catalog_error.as_ref(),
        );
        let inspection = self
            .inspection_target
            .as_ref()
            .map(|target| self.inspection_view(target));
        SessionManagementSnapshot {
            revision: self.revision,
            host_id: self.scope.host_id.clone(),
            session: self.scope.ref_of(),
            catalog,
            catalog_status: self.catalog_status,
            catalog_error: self.catalog_error.clone(),
            picker,
            effective_model,
            model_badge_state,
            session_model: self
                .session_model
                .as_ref()
                .map(|model| model.clone().into()),
            session_model_status: self.session_model_status,
            session_model_error: self.session_model_error.clone(),
            selection: self.selection.clone(),
            create: self.create.clone(),
            fork: self.fork.clone(),
            retained_mutation: self.retained_mutation.clone(),
            inspection,
            details: self.details.clone(),
            details_status: self.details_status,
            details_error: self.details_error.clone(),
            agents: self.agents.clone(),
            agents_host_id: self.agents_host_id.clone(),
            agents_status: self.agents_status,
            agents_error: self.agents_error.clone(),
            create_supported: self.create_supported,
            create_supported_known: self.create_supported_known,
            create_supported_error: self.create_supported_error.clone(),
            can_create: self.create_supported_known
                && self.create_supported
                && !self.agents.is_empty(),
        }
    }

    /// Whether `session` is the currently attached active conversation scope.
    pub(crate) fn is_active_session(&self, session: &SessionRef) -> bool {
        !session.host_id.is_empty()
            && !session.session_id.is_empty()
            && self.scope.host_id == session.host_id
            && self.scope.session_id == session.session_id
    }

    pub(crate) fn has_active_session(&self) -> bool {
        !self.scope.session_id.is_empty()
    }

    fn inspection_view(&self, target: &SessionRef) -> AppSessionInspection {
        let active = self.is_active_session(target);
        let (
            catalog,
            catalog_status,
            catalog_error,
            model,
            model_status,
            model_error,
            selection,
            stale,
        ) = if active {
            (
                self.catalog.as_ref(),
                self.catalog_status,
                self.catalog_error.as_ref(),
                self.session_model.as_ref(),
                self.session_model_status,
                self.session_model_error.as_ref(),
                &self.selection,
                self.stale,
            )
        } else {
            (
                self.inspection_catalog.as_ref(),
                self.inspection_catalog_status,
                self.inspection_catalog_error.as_ref(),
                self.inspection_model.as_ref(),
                self.inspection_model_status,
                self.inspection_model_error.as_ref(),
                &self.inspection_selection,
                self.inspection_stale,
            )
        };
        let catalog_view = catalog.map(catalog_view);
        let picker = catalog.map(|catalog| picker_view(catalog, model, stale));
        let effective_model = picker
            .as_ref()
            .and_then(|picker| picker.effective.clone())
            .or_else(|| effective_model_view(None, model));
        let model_badge_state = model_badge_state(
            effective_model.as_ref(),
            model_status,
            catalog_status,
            catalog_error,
        );
        AppSessionInspection {
            session: target.clone(),
            display: self.inspection_display.clone(),
            details: self.details.clone(),
            details_status: self.details_status,
            details_error: self.details_error.clone(),
            catalog: catalog_view,
            catalog_status,
            catalog_error: catalog_error.cloned(),
            picker,
            effective_model,
            model_badge_state,
            session_model: model.map(|model| model.clone().into()),
            session_model_status: model_status,
            session_model_error: model_error.cloned(),
            selection: selection.clone(),
        }
    }

    /// The session the inspection projection currently describes.
    pub(crate) fn inspection_target(&self) -> Option<&SessionRef> {
        self.inspection_target.as_ref()
    }

    /// The last loaded detail read for the inspected session.
    pub(crate) fn details(&self) -> Option<&AppSessionDetail> {
        self.details.as_ref()
    }

    /// Resolve one Agent display name only from the catalog loaded for the
    /// owning Host, mirroring the details sheet's Host scoping.
    pub(crate) fn agent_name(&self, host_id: &str, instance_id: &str) -> Option<String> {
        if instance_id.is_empty() || self.agents_host_id != host_id {
            return None;
        }
        self.agents
            .iter()
            .find(|agent| agent.agent_id == instance_id)
            .map(|agent| agent.name.clone())
            .filter(|name| !name.is_empty())
    }

    /// Replace the inspected session's display projection.
    ///
    /// Bumps only on a changed projection, so the management snapshot keeps its
    /// own update granularity.
    pub(crate) fn set_inspection_display(&mut self, display: AppSessionDisplay) {
        if self.inspection_display != display {
            self.inspection_display = display;
            self.bump();
        }
    }

    pub(crate) fn set_scope(&mut self, host_id: &str, session_id: Option<&str>) {
        let session_id = session_id.unwrap_or_default();
        if !self.scope.matches(host_id, session_id) {
            // If the session being inspected was the active one, keep its
            // model projection available through the inspection slot after the
            // conversation moves to another scope.
            if let (Some(previous), Some(target)) =
                (self.scope.ref_of(), self.inspection_target.clone())
            {
                if previous == target {
                    self.inspection_catalog = self.catalog.clone();
                    self.inspection_catalog_status = self.catalog_status;
                    self.inspection_catalog_error = self.catalog_error.clone();
                    self.inspection_stale = self.stale;
                    self.inspection_model = self.session_model.clone();
                    self.inspection_model_status = self.session_model_status;
                    self.inspection_model_error = self.session_model_error.clone();
                    self.inspection_selection = self.selection.clone();
                }
            }
            self.scope = Scope {
                host_id: host_id.to_owned(),
                session_id: session_id.to_owned(),
            };
            let cache_key = if !host_id.is_empty() && !session_id.is_empty() {
                Some((host_id.to_owned(), session_id.to_owned()))
            } else {
                None
            };
            self.catalog = cache_key
                .as_ref()
                .and_then(|key| self.lookup_cached_catalog(&key.0, &key.1));
            self.catalog_fence.invalidate();
            self.catalog_status = if self.catalog.is_some() {
                LoadStatus::Ready
            } else {
                LoadStatus::Idle
            };
            self.catalog_error = None;
            self.session_model = cache_key
                .as_ref()
                .and_then(|key| self.cached_session_models.get(key).cloned());
            self.session_model_fence.invalidate();
            self.session_model_status = if self.session_model.is_some() {
                LoadStatus::Ready
            } else {
                LoadStatus::Idle
            };
            self.session_model_error = None;
            self.stale = false;
            self.selection = ModelSelectionView::default();
            self.selection_fence.invalidate();
            self.create = CreateSessionView::default();
            self.create_fence.invalidate();
            self.fork = ForkSessionView::default();
            self.fork_fence.invalidate();
            self.bump();
        }
        if !host_id.is_empty() && self.agents_host_id != host_id {
            self.agents.clear();
            self.agents_host_id = host_id.to_owned();
            self.agents_status = LoadStatus::Idle;
            self.agents_error = None;
            self.create_supported = false;
            self.create_supported_known = false;
            self.create_supported_error = None;
            self.bump();
        }
    }

    /// Release a session-bound management scope while keeping its Host.
    ///
    /// Closing the open conversation ends the active management scope. The
    /// existing inspection projections are preserved by `set_scope`'s handoff
    /// rule; a Host-only scope is left untouched.
    pub(crate) fn release_session_scope(&mut self) {
        if self.scope.session_id.is_empty() {
            return;
        }
        let host_id = self.scope.host_id.clone();
        self.set_scope(&host_id, None);
    }

    pub(crate) fn begin_catalog(&mut self) -> OpToken {
        let token = self.catalog_fence.begin();
        self.catalog_status = LoadStatus::Loading;
        self.catalog_error = None;
        self.bump();
        token
    }

    /// Explicitly validate a captured catalog load before its result may apply.
    ///
    /// Catalog persistence used to rely on `resolve_session_agent`'s incidental
    /// `record_session_agent`/`forget_session_agent` side effects to invalidate
    /// the fence when the mapping moved. This predicate makes the apply gate
    /// independent of those side effects: it requires the same active or
    /// inspection target, the captured generation, and the Agent resolved for
    /// the load. If the target/fence is ours but attribution has drifted without
    /// an intervening invalidation, it closes this generation and clears the
    /// projection so a late catalog cannot render.
    pub(crate) fn catalog_generation_is_current(
        &mut self,
        session: &SessionRef,
        active: bool,
        generation: OpToken,
        expected_agent: Option<&str>,
    ) -> bool {
        let target_current = if active {
            self.is_active_session(session)
        } else {
            self.inspection_target.as_ref() == Some(session)
        };
        let fence_current = if active {
            self.catalog_fence.accepts(generation)
        } else {
            self.inspection_catalog_fence.accepts(generation)
        };
        if !target_current || !fence_current {
            return false;
        }
        if self
            .agent_id_for(&session.host_id, &session.session_id)
            .as_deref()
            != expected_agent
        {
            self.refresh_agent_bound_projections(&session.host_id, &session.session_id, None);
            self.bump();
            return false;
        }
        true
    }

    pub(crate) fn apply_catalog(&mut self, token: OpToken, catalog: ModelCatalog) {
        if !self.catalog_fence.accepts(token) {
            return;
        }
        if !self.scope.host_id.is_empty() && !self.scope.session_id.is_empty() {
            let host_id = self.scope.host_id.clone();
            let session_id = self.scope.session_id.clone();
            self.cache_catalog_for(&host_id, &session_id, &catalog);
        }
        self.catalog = Some(catalog);
        self.catalog_status = LoadStatus::Ready;
        self.catalog_error = None;
        self.stale = false;
        if self.selection.status == MutationStatus::Failed
            && self
                .selection
                .error
                .as_ref()
                .is_some_and(|error| error.code == crate::app_state::error::ErrorCode::StaleCatalog)
        {
            self.selection = ModelSelectionView::default();
        }
        self.bump();
    }

    /// Seed the catalog directly for offline scenario fixtures.
    pub(crate) fn seed_catalog(&mut self, catalog: ModelCatalog) {
        let token = self.catalog_fence.begin();
        self.apply_catalog(token, catalog);
    }

    pub(crate) fn fail_catalog(&mut self, token: OpToken, error: AppError) {
        if !self.catalog_fence.accepts(token) {
            return;
        }
        self.catalog_status = LoadStatus::Failed;
        self.catalog_error = Some(error);
        self.bump();
    }

    pub(crate) fn begin_session_model(&mut self) -> OpToken {
        let token = self.session_model_fence.begin();
        self.session_model_status = LoadStatus::Loading;
        self.session_model_error = None;
        self.bump();
        token
    }

    /// Bind a passive-model read that is part of another action (such as a
    /// catalog load or model selection) without changing the visible load
    /// status.
    pub(crate) fn prepare_session_model_read(&mut self) -> OpToken {
        self.session_model_fence.begin()
    }

    pub(crate) fn apply_session_model(&mut self, token: OpToken, model: SessionModel) -> bool {
        if !self.session_model_fence.accepts(token) {
            return false;
        }
        if !self.scope.host_id.is_empty() && !self.scope.session_id.is_empty() {
            self.cached_session_models.insert(
                (self.scope.host_id.clone(), self.scope.session_id.clone()),
                model.clone(),
            );
        }
        self.session_model = Some(model);
        self.session_model_status = LoadStatus::Ready;
        self.session_model_error = None;
        self.bump();
        true
    }

    /// Seed the passive session model directly for offline scenario fixtures.
    pub(crate) fn seed_session_model(&mut self, model: SessionModel) {
        let token = self.session_model_fence.begin();
        self.apply_session_model(token, model);
    }

    /// Hydrate a locally persisted session model without overwriting a live
    /// model already loaded in memory.
    pub(crate) fn seed_cached_session_model(
        &mut self,
        host_id: &str,
        session_id: &str,
        model: SessionModel,
    ) {
        if host_id.is_empty() || session_id.is_empty() {
            return;
        }
        let key = (host_id.to_owned(), session_id.to_owned());
        self.cached_session_models
            .entry(key)
            .or_insert_with(|| model.clone());
        let mut changed = false;
        if self.session_model.is_none() && self.scope.matches(host_id, session_id) {
            self.session_model = Some(model.clone());
            if self.session_model_status == LoadStatus::Idle {
                self.session_model_status = LoadStatus::Ready;
            }
            changed = true;
        }
        if self.inspection_model.is_none()
            && self
                .inspection_target
                .as_ref()
                .is_some_and(|target| target.host_id == host_id && target.session_id == session_id)
        {
            self.inspection_model = Some(model);
            if self.inspection_model_status == LoadStatus::Idle {
                self.inspection_model_status = LoadStatus::Ready;
            }
            changed = true;
        }
        if changed {
            self.bump();
        }
    }

    /// Read the in-memory cached session model for `(host_id, session_id)`.
    pub(crate) fn cached_session_model(
        &self,
        host_id: &str,
        session_id: &str,
    ) -> Option<SessionModel> {
        self.cached_session_models
            .get(&(host_id.to_owned(), session_id.to_owned()))
            .cloned()
    }

    pub(crate) fn fail_session_model(&mut self, token: OpToken, error: AppError) {
        if !self.session_model_fence.accepts(token) {
            return;
        }
        self.session_model_status = LoadStatus::Failed;
        self.session_model_error = Some(error);
        self.bump();
    }

    /// Move the inspection slot to one session, discarding data for another
    /// target and restoring per-session cached model state when present.
    fn set_inspection_target(&mut self, session: &SessionRef) {
        if self.inspection_target.as_ref() == Some(session) {
            return;
        }
        self.inspection_target = Some(session.clone());
        self.inspection_display = AppSessionDisplay::default();
        let cache_key = if !session.host_id.is_empty() && !session.session_id.is_empty() {
            Some((session.host_id.clone(), session.session_id.clone()))
        } else {
            None
        };
        self.inspection_catalog = cache_key
            .as_ref()
            .and_then(|key| self.lookup_cached_catalog(&key.0, &key.1));
        self.inspection_catalog_fence.invalidate();
        self.inspection_catalog_status = if self.inspection_catalog.is_some() {
            LoadStatus::Ready
        } else {
            LoadStatus::Idle
        };
        self.inspection_catalog_error = None;
        self.inspection_stale = false;
        self.inspection_model = cache_key
            .as_ref()
            .and_then(|key| self.cached_session_models.get(key).cloned());
        self.inspection_model_fence.invalidate();
        self.inspection_model_status = if self.inspection_model.is_some() {
            LoadStatus::Ready
        } else {
            LoadStatus::Idle
        };
        self.inspection_model_error = None;
        self.inspection_selection = ModelSelectionView::default();
        self.inspection_selection_fence.invalidate();
        self.details_fence.invalidate();
        self.details = None;
        self.details_status = LoadStatus::Idle;
        self.details_error = None;
        self.bump();
    }

    pub(crate) fn begin_details(&mut self, session: &SessionRef) -> OpToken {
        self.set_inspection_target(session);
        let token = self.details_fence.begin();
        self.details_status = LoadStatus::Loading;
        self.details_error = None;
        self.bump();
        token
    }

    pub(crate) fn apply_details(&mut self, token: OpToken, detail: AppSessionDetail) {
        let target_matches = self.inspection_target.as_ref().is_some_and(|target| {
            target.host_id == detail.host_id && target.session_id == detail.session_id
        });
        if !self.details_fence.accepts(token) || !target_matches {
            return;
        }
        self.details = Some(detail);
        self.details_status = LoadStatus::Ready;
        self.details_error = None;
        self.bump();
    }

    pub(crate) fn fail_details(&mut self, token: OpToken, error: AppError) {
        if !self.details_fence.accepts(token) || self.inspection_target.is_none() {
            return;
        }
        self.details_status = LoadStatus::Failed;
        self.details_error = Some(error);
        self.bump();
    }

    pub(crate) fn begin_inspection_catalog(&mut self, session: &SessionRef) -> OpToken {
        self.set_inspection_target(session);
        let token = self.inspection_catalog_fence.begin();
        self.inspection_catalog_status = LoadStatus::Loading;
        self.inspection_catalog_error = None;
        self.bump();
        token
    }

    pub(crate) fn apply_inspection_catalog(&mut self, token: OpToken, catalog: ModelCatalog) {
        if !self.inspection_catalog_fence.accepts(token) {
            return;
        }
        if let Some(target) = &self.inspection_target {
            if !target.host_id.is_empty() && !target.session_id.is_empty() {
                let host_id = target.host_id.clone();
                let session_id = target.session_id.clone();
                self.cache_catalog_for(&host_id, &session_id, &catalog);
            }
        }
        self.inspection_catalog = Some(catalog);
        self.inspection_catalog_status = LoadStatus::Ready;
        self.inspection_catalog_error = None;
        self.inspection_stale = false;
        if self.inspection_selection.status == MutationStatus::Failed
            && self
                .inspection_selection
                .error
                .as_ref()
                .is_some_and(|error| error.code == crate::app_state::error::ErrorCode::StaleCatalog)
        {
            self.inspection_selection = ModelSelectionView::default();
        }
        self.bump();
    }

    pub(crate) fn fail_inspection_catalog(&mut self, token: OpToken, error: AppError) {
        if !self.inspection_catalog_fence.accepts(token) {
            return;
        }
        self.inspection_catalog_status = LoadStatus::Failed;
        self.inspection_catalog_error = Some(error);
        self.bump();
    }

    pub(crate) fn begin_inspection_session_model(&mut self, session: &SessionRef) -> OpToken {
        self.set_inspection_target(session);
        let token = self.inspection_model_fence.begin();
        self.inspection_model_status = LoadStatus::Loading;
        self.inspection_model_error = None;
        self.bump();
        token
    }

    pub(crate) fn prepare_inspection_session_model_read(
        &mut self,
        session: &SessionRef,
    ) -> OpToken {
        self.set_inspection_target(session);
        self.inspection_model_fence.begin()
    }

    pub(crate) fn apply_inspection_session_model(
        &mut self,
        token: OpToken,
        model: SessionModel,
    ) -> bool {
        if !self.inspection_model_fence.accepts(token) {
            return false;
        }
        if let Some(target) = &self.inspection_target {
            if !target.host_id.is_empty() && !target.session_id.is_empty() {
                self.cached_session_models.insert(
                    (target.host_id.clone(), target.session_id.clone()),
                    model.clone(),
                );
            }
        }
        self.inspection_model = Some(model);
        self.inspection_model_status = LoadStatus::Ready;
        self.inspection_model_error = None;
        self.bump();
        true
    }

    pub(crate) fn fail_inspection_session_model(&mut self, token: OpToken, error: AppError) {
        if !self.inspection_model_fence.accepts(token) {
            return;
        }
        self.inspection_model_status = LoadStatus::Failed;
        self.inspection_model_error = Some(error);
        self.bump();
    }

    pub(crate) fn inspection_contains(&self, session: &SessionRef, choice: &ModelChoice) -> bool {
        self.inspection_target.as_ref() == Some(session)
            && self
                .inspection_catalog
                .as_ref()
                .is_some_and(|catalog| is_choice_contained(catalog, choice))
    }

    pub(crate) fn begin_inspection_selection(
        &mut self,
        session: &SessionRef,
        choice: &ModelChoice,
        contained: bool,
    ) -> OpToken {
        self.set_inspection_target(session);
        let token = self.inspection_selection_fence.begin();
        if contained {
            self.inspection_stale = false;
            self.inspection_selection = ModelSelectionView {
                status: MutationStatus::Submitting,
                selected: Some(choice.into()),
                default_persistence: None,
                error: None,
                ..ModelSelectionView::default()
            };
        } else {
            self.inspection_stale = true;
            self.inspection_selection = ModelSelectionView {
                status: MutationStatus::Failed,
                selected: Some(choice.into()),
                default_persistence: None,
                error: Some(AppError::from_code("stale_catalog")),
                ..ModelSelectionView::default()
            };
        }
        self.bump();
        token
    }

    pub(crate) fn apply_inspection_selection_receipt(
        &mut self,
        token: OpToken,
        handle: &CommandHandle,
    ) {
        if !self.inspection_selection_fence.accepts(token) {
            return;
        }
        let Some(receipt) = &handle.model_selection else {
            return;
        };
        self.inspection_selection = ModelSelectionView {
            status: MutationStatus::Confirmed,
            selected: receipt.selected.as_ref().map(Into::into),
            default_persistence: Some(receipt.default_persistence.clone()),
            error: None,
            effect_scope: Some(receipt.effect_scope.clone()),
            command: Some(command_view(handle)),
            default_persistence_confirmed: matches!(
                receipt.default_persistence.to_ascii_lowercase().as_str(),
                "persisted" | "confirmed" | "succeeded"
            ),
            submitted: !handle.command_id.is_empty(),
        };
        self.bump();
    }

    pub(crate) fn fail_inspection_selection(&mut self, token: OpToken, error: AppError) {
        if !self.inspection_selection_fence.accepts(token) {
            return;
        }
        let status = match error.code {
            crate::app_state::error::ErrorCode::UnknownResult
            | crate::app_state::error::ErrorCode::Timeout => MutationStatus::Uncertain,
            _ => MutationStatus::Failed,
        };
        self.inspection_selection.status = status;
        self.inspection_selection.error = Some(error);
        self.bump();
    }

    /// Rebind the Agent projection to one Host.
    ///
    /// Agent rows and create support are Host-scoped. Keeping the previous
    /// Host's rows while a different Host loads would pair one Host's identity
    /// with another Host's Agents, and `can_create` would stay true with a
    /// stale support flag. Reset both whenever the Host changes.
    fn switch_agents_host(&mut self, host_id: &str) {
        if !host_id.is_empty() && self.agents_host_id != host_id {
            self.agents.clear();
            self.agents_status = LoadStatus::Idle;
            self.agents_error = None;
            self.create_supported = false;
            self.create_supported_known = false;
            self.create_supported_error = None;
        }
        self.agents_host_id = host_id.to_owned();
    }

    fn accepts_agents_result(&self, host_id: &str) -> bool {
        self.agents_host_id.is_empty() || self.agents_host_id == host_id
    }

    pub(crate) fn begin_agents(&mut self, host_id: &str) -> OpToken {
        self.switch_agents_host(host_id);
        let token = self.agents_fence.begin();
        self.agents_status = LoadStatus::Loading;
        self.agents_error = None;
        self.bump();
        token
    }

    pub(crate) fn apply_agents(
        &mut self,
        token: OpToken,
        host_id: &str,
        agents: Vec<AppSessionAgent>,
    ) {
        if !self.agents_fence.accepts(token) || !self.accepts_agents_result(host_id) {
            return;
        }
        self.agents = agents;
        self.agents_host_id = host_id.to_owned();
        self.agents_status = LoadStatus::Ready;
        self.agents_error = None;
        self.bump();
    }

    pub(crate) fn fail_agents(&mut self, token: OpToken, host_id: &str, error: AppError) {
        if !self.agents_fence.accepts(token) || !self.accepts_agents_result(host_id) {
            return;
        }
        self.agents.clear();
        self.agents_host_id = host_id.to_owned();
        self.agents_status = LoadStatus::Failed;
        self.agents_error = Some(error);
        self.bump();
    }

    pub(crate) fn apply_create_agents(
        &mut self,
        token: OpToken,
        host_id: &str,
        agents: Vec<AppSessionAgent>,
    ) {
        if !self.agents_fence.accepts(token) || !self.accepts_agents_result(host_id) {
            return;
        }
        let supported = !agents.is_empty();
        self.agents = agents;
        self.agents_host_id = host_id.to_owned();
        self.agents_status = LoadStatus::Ready;
        self.agents_error = None;
        self.create_supported = supported;
        self.create_supported_known = true;
        self.create_supported_error = None;
        self.bump();
    }

    pub(crate) fn fail_create_agents(&mut self, token: OpToken, host_id: &str, error: AppError) {
        if !self.agents_fence.accepts(token) || !self.accepts_agents_result(host_id) {
            return;
        }
        self.agents.clear();
        self.agents_host_id = host_id.to_owned();
        self.agents_status = LoadStatus::Failed;
        self.agents_error = Some(error.clone());
        self.create_supported = false;
        self.create_supported_known = true;
        self.create_supported_error = Some(error);
        self.bump();
    }

    pub(crate) fn begin_create_support(&mut self, host_id: &str) -> OpToken {
        self.switch_agents_host(host_id);
        let token = self.support_fence.begin();
        self.create_supported_known = false;
        self.create_supported_error = None;
        self.bump();
        token
    }

    pub(crate) fn apply_create_support(&mut self, token: OpToken, host_id: &str, supported: bool) {
        if !self.support_fence.accepts(token) || !self.accepts_agents_result(host_id) {
            return;
        }
        self.agents_host_id = host_id.to_owned();
        self.create_supported = supported;
        self.create_supported_known = true;
        self.create_supported_error = None;
        self.bump();
    }

    pub(crate) fn fail_create_support(&mut self, token: OpToken, host_id: &str, error: AppError) {
        if !self.support_fence.accepts(token) || !self.accepts_agents_result(host_id) {
            return;
        }
        self.agents_host_id = host_id.to_owned();
        self.create_supported = false;
        self.create_supported_known = true;
        self.create_supported_error = Some(error);
        self.bump();
    }

    /// Whether the loaded catalog still contains the requested choice.
    pub(crate) fn contains(&self, choice: &ModelChoice) -> bool {
        self.catalog
            .as_ref()
            .is_some_and(|catalog| is_choice_contained(catalog, choice))
    }

    pub(crate) fn begin_selection(&mut self, choice: &ModelChoice, contained: bool) -> OpToken {
        let token = self.selection_fence.begin();
        if contained {
            self.stale = false;
            self.selection = ModelSelectionView {
                status: MutationStatus::Submitting,
                selected: Some(choice.into()),
                default_persistence: None,
                error: None,
                ..ModelSelectionView::default()
            };
        } else {
            self.stale = true;
            self.selection = ModelSelectionView {
                status: MutationStatus::Failed,
                selected: Some(choice.into()),
                default_persistence: None,
                error: Some(AppError::from_code("stale_catalog")),
                ..ModelSelectionView::default()
            };
        }
        self.bump();
        token
    }

    pub(crate) fn apply_selection(
        &mut self,
        token: OpToken,
        receipt: &ModelSelectionReceipt,
        handle: &CommandHandle,
    ) {
        if !self.selection_fence.accepts(token) {
            return;
        }
        self.selection = ModelSelectionView {
            status: MutationStatus::Confirmed,
            selected: receipt.selected.as_ref().map(Into::into),
            default_persistence: Some(receipt.default_persistence.clone()),
            error: None,
            effect_scope: Some(receipt.effect_scope.clone()),
            command: Some(command_view(handle)),
            default_persistence_confirmed: matches!(
                receipt.default_persistence.to_ascii_lowercase().as_str(),
                "persisted" | "confirmed" | "succeeded"
            ),
            submitted: !handle.command_id.is_empty(),
        };
        self.bump();
    }

    pub(crate) fn apply_selection_receipt(&mut self, token: OpToken, handle: &CommandHandle) {
        if !self.selection_fence.accepts(token) {
            return;
        }
        if let Some(receipt) = &handle.model_selection {
            self.apply_selection(token, receipt, handle);
        }
    }

    /// Confirm a selection receipt, update the effective session model from the
    /// confirmed receipt in the same transaction, and fence out session-model
    /// reads that started before it.
    ///
    /// Applying the receipt, projecting `receipt.selected` into `session_model`,
    /// and advancing the session-model read generation must be one atomic
    /// transaction: the UI clears its submitting indicator and moves the active
    /// checkmark in the same snapshot, and any passive read already in flight
    /// when the selection commits is rejected instead of reverting it.
    pub(crate) fn confirm_selection(
        &mut self,
        selection: OpToken,
        handle: &CommandHandle,
    ) -> Option<OpToken> {
        if !self.selection_fence.accepts(selection) {
            return None;
        }
        self.apply_selection_receipt(selection, handle);
        let model_token = self.prepare_session_model_read();
        if let Some(selected) = handle
            .model_selection
            .as_ref()
            .and_then(|receipt| receipt.selected.as_ref())
        {
            let updated = session_model_after_selection(
                self.session_model.as_ref(),
                self.catalog.as_ref(),
                selected,
            );
            self.apply_session_model(model_token, updated);
        }
        Some(model_token)
    }

    /// Inspection-scope counterpart of [`Self::confirm_selection`]: apply the
    /// receipt, update the inspected session model from `receipt.selected`, and
    /// advance the inspected session's model-read generation in one atomic
    /// transaction.
    pub(crate) fn confirm_inspection_selection(
        &mut self,
        selection: OpToken,
        handle: &CommandHandle,
    ) -> Option<OpToken> {
        if !self.inspection_selection_fence.accepts(selection) {
            return None;
        }
        self.apply_inspection_selection_receipt(selection, handle);
        let target = self.inspection_target.clone()?;
        let model_token = self.prepare_inspection_session_model_read(&target);
        if let Some(selected) = handle
            .model_selection
            .as_ref()
            .and_then(|receipt| receipt.selected.as_ref())
        {
            let updated = session_model_after_selection(
                self.inspection_model.as_ref(),
                self.inspection_catalog.as_ref(),
                selected,
            );
            self.apply_inspection_session_model(model_token, updated);
        }
        Some(model_token)
    }

    pub(crate) fn fail_selection(&mut self, token: OpToken, error: AppError) {
        if !self.selection_fence.accepts(token) {
            return;
        }
        let status = match error.code {
            crate::app_state::error::ErrorCode::UnknownResult
            | crate::app_state::error::ErrorCode::Timeout => MutationStatus::Uncertain,
            _ => MutationStatus::Failed,
        };
        self.selection.status = status;
        self.selection.error = Some(error);
        self.bump();
    }

    pub(crate) fn clear_stale(&mut self) {
        let mut changed = false;
        if self.stale {
            self.stale = false;
            if self.selection.status == MutationStatus::Failed
                && self.selection.error.as_ref().is_some_and(|error| {
                    error.code == crate::app_state::error::ErrorCode::StaleCatalog
                })
            {
                self.selection = ModelSelectionView::default();
            }
            changed = true;
        }
        if self.inspection_stale {
            self.inspection_stale = false;
            if self.inspection_selection.status == MutationStatus::Failed
                && self
                    .inspection_selection
                    .error
                    .as_ref()
                    .is_some_and(|error| {
                        error.code == crate::app_state::error::ErrorCode::StaleCatalog
                    })
            {
                self.inspection_selection = ModelSelectionView::default();
            }
            changed = true;
        }
        if changed {
            self.bump();
        }
    }

    pub(crate) fn begin_create(&mut self, host_id: &str) -> OpToken {
        self.create_host_id = host_id.to_owned();
        self.retained_mutation = None;
        let token = self.create_fence.begin();
        self.create_pending = Some((token, host_id.to_owned()));
        self.create = CreateSessionView {
            status: MutationStatus::Submitting,
            ..CreateSessionView::default()
        };
        self.bump();
        token
    }

    pub(crate) fn apply_create(&mut self, token: OpToken, handle: &CommandHandle) {
        // Only the current pending create may project or retain. A newer
        // create supersedes this token (fully ignored); a scope change leaves
        // the pending entry intact so its result is still retained under the
        // Host captured when it began.
        let host_id = if let Some((pending, host_id)) = &self.create_pending {
            if *pending != token {
                return;
            }
            host_id.clone()
        } else if self.create_fence.accepts(token) {
            // A repeated completion for the just-finished create.
            self.create_host_id.clone()
        } else {
            return;
        };
        self.create_pending = None;
        let receipt = handle.lifecycle_receipt.as_ref();
        let confirmed_session_id = confirmed_session_id(receipt);
        let has_identity = confirmed_session_id.is_some();
        let retained_changed = if let Some(session_id) = confirmed_session_id {
            self.retained_mutation = Some(AppRetainedMutation {
                kind: "create".to_owned(),
                mutation: RetainedMutationKind::Create,
                host_id,
                session_id,
            });
            true
        } else {
            false
        };
        if !self.create_fence.accepts(token) {
            if retained_changed {
                self.bump();
            }
            return;
        }
        let session_id = receipt
            .map(|receipt| receipt.session_id.clone())
            .filter(|id| !id.is_empty());
        self.create = CreateSessionView {
            status: lifecycle_status(handle.status, receipt),
            session_id: has_identity.then_some(session_id).flatten(),
            error: failed_lifecycle_error(receipt),
            retryable: receipt.is_some_and(|receipt| receipt.retryable),
            command: Some(command_view(handle)),
            disposition: receipt.map(|receipt| receipt.disposition.clone()),
            warning_code: receipt.and_then(|receipt| receipt.warning_code.clone()),
            operation_id: receipt.and_then(|receipt| receipt.operation_id.clone()),
            phase: receipt.and_then(|receipt| receipt.phase.clone()),
            reason_code: receipt.and_then(|receipt| receipt.reason_code.clone()),
            reconcile_mode: receipt.and_then(|receipt| receipt.reconcile_mode.clone()),
            reconcile_key: receipt.and_then(|receipt| receipt.reconcile_key.clone()),
        };
        self.bump();
    }

    pub(crate) fn fail_create(&mut self, token: OpToken, error: AppError) {
        if self
            .create_pending
            .as_ref()
            .is_some_and(|(pending, _)| *pending == token)
        {
            self.create_pending = None;
        }
        if !self.create_fence.accepts(token) {
            return;
        }
        self.create = CreateSessionView {
            status: MutationStatus::Failed,
            error: Some(error.clone()),
            retryable: error.retryable,
            ..CreateSessionView::default()
        };
        self.bump();
    }

    pub(crate) fn begin_fork(&mut self, host_id: &str) -> OpToken {
        self.fork_host_id = host_id.to_owned();
        self.retained_mutation = None;
        let token = self.fork_fence.begin();
        self.fork_pending = Some((token, host_id.to_owned()));
        self.fork = ForkSessionView {
            status: MutationStatus::Submitting,
            ..ForkSessionView::default()
        };
        self.bump();
        token
    }

    pub(crate) fn apply_fork(&mut self, token: OpToken, outcome: &ForkOutcome) -> bool {
        // Same per-operation ownership as create: the Host captured when this
        // fork began belongs to its retention, and a newer fork supersedes it
        // completely. A scope change only fences the scoped display.
        let host_id = if let Some((pending, host_id)) = &self.fork_pending {
            if *pending != token {
                return false;
            }
            host_id.clone()
        } else if self.fork_fence.accepts(token) {
            self.fork_host_id.clone()
        } else {
            return false;
        };
        self.fork_pending = None;
        let receipt = outcome.handle.lifecycle_receipt.as_ref();
        let confirmed_session_id = confirmed_session_id(receipt);
        let created = confirmed_session_id.is_some();
        let retained_changed = if let Some(session_id) = confirmed_session_id {
            self.retained_mutation = Some(AppRetainedMutation {
                kind: "fork".to_owned(),
                mutation: RetainedMutationKind::Fork,
                host_id,
                session_id,
            });
            true
        } else {
            false
        };
        if !self.fork_fence.accepts(token) {
            if retained_changed {
                self.bump();
            }
            return false;
        }
        self.fork = ForkSessionView {
            status: lifecycle_status(outcome.handle.status, receipt),
            child_session_id: created
                .then(|| receipt.map(|receipt| receipt.session_id.clone()))
                .flatten(),
            working_directory: outcome.working_directory.clone(),
            working_directory_error: outcome
                .working_directory_error
                .as_deref()
                .map(AppError::from_code),
            error: failed_lifecycle_error(receipt),
            parent_session_id: receipt.and_then(|receipt| receipt.parent_session_id.clone()),
            command: Some(command_view(&outcome.handle)),
            disposition: receipt.map(|receipt| receipt.disposition.clone()),
            warning_code: receipt.and_then(|receipt| receipt.warning_code.clone()),
            operation_id: receipt.and_then(|receipt| receipt.operation_id.clone()),
            phase: receipt.and_then(|receipt| receipt.phase.clone()),
            reason_code: receipt.and_then(|receipt| receipt.reason_code.clone()),
            retryable: receipt.is_some_and(|receipt| receipt.retryable),
            reconcile_mode: receipt.and_then(|receipt| receipt.reconcile_mode.clone()),
            reconcile_key: receipt.and_then(|receipt| receipt.reconcile_key.clone()),
            child: None,
            child_error: None,
        };
        self.bump();
        true
    }

    /// Attach the authoritative child detail read to a confirmed fork.
    pub(crate) fn apply_fork_child(&mut self, token: OpToken, detail: AppSessionDetail) {
        if !self.fork_fence.accepts(token) {
            return;
        }
        self.fork.child = Some(detail);
        self.fork.child_error = None;
        self.bump();
    }

    /// Record a failed child detail read without discarding the confirmed fork.
    pub(crate) fn fail_fork_child(&mut self, token: OpToken, error: AppError) {
        if !self.fork_fence.accepts(token) {
            return;
        }
        self.fork.child = None;
        self.fork.child_error = Some(error);
        self.bump();
    }

    pub(crate) fn fail_fork(&mut self, token: OpToken, error: AppError) {
        if self
            .fork_pending
            .as_ref()
            .is_some_and(|(pending, _)| *pending == token)
        {
            self.fork_pending = None;
        }
        if !self.fork_fence.accepts(token) {
            return;
        }
        self.fork = ForkSessionView {
            status: MutationStatus::Failed,
            error: Some(error),
            ..ForkSessionView::default()
        };
        self.bump();
    }
}

/// The session identity a lifecycle receipt confirms as created.
fn confirmed_session_id(receipt: Option<&LifecycleReceipt>) -> Option<String> {
    receipt
        .filter(|receipt| {
            !receipt.session_id.is_empty()
                && matches!(receipt.disposition.as_str(), "READY" | "READY_WITH_WARNING")
        })
        .map(|receipt| receipt.session_id.clone())
}

/// Project the operation outcome, not only the command transport status.
/// A host can settle a command successfully (`Succeeded`) while the lifecycle
/// receipt says the operation itself was `FAILED` or `UNKNOWN`.
fn lifecycle_status(status: OnlineStatus, receipt: Option<&LifecycleReceipt>) -> MutationStatus {
    match receipt.map(|receipt| receipt.disposition.as_str()) {
        Some("READY" | "READY_WITH_WARNING") => MutationStatus::Confirmed,
        Some("FAILED") => MutationStatus::Failed,
        Some("UNKNOWN") => MutationStatus::Uncertain,
        _ => mutation_status(status),
    }
}

fn failed_lifecycle_error(receipt: Option<&LifecycleReceipt>) -> Option<AppError> {
    let receipt = receipt.filter(|receipt| receipt.disposition == "FAILED")?;
    Some(AppError::from_code(
        receipt.reason_code.as_deref().unwrap_or("failed"),
    ))
}

fn session_model_after_selection(
    current: Option<&SessionModel>,
    catalog: Option<&ModelCatalog>,
    selected: &ModelChoice,
) -> SessionModel {
    let last_used = current.and_then(|model| model.last_used.clone());
    let default_selection = current
        .and_then(|model| model.default_selection.clone())
        .or_else(|| catalog.and_then(|catalog| catalog.default_selection.clone()));
    let equal = last_used.as_ref().is_some_and(|last| last == selected);
    SessionModel {
        pending: if equal { None } else { Some(selected.clone()) },
        last_used,
        default_selection,
        default_is_fallback: false,
        next: Some(selected.clone()),
        pending_known: !equal,
    }
}

fn mutation_status(status: OnlineStatus) -> MutationStatus {
    match status {
        OnlineStatus::Succeeded => MutationStatus::Confirmed,
        OnlineStatus::Failed | OnlineStatus::Rejected | OnlineStatus::HostOffline => {
            MutationStatus::Failed
        }
        _ => MutationStatus::Uncertain,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{
        CommandHandle, LifecycleReceipt, ModelCatalog, ModelEffort, ModelEntry, ModelProvider,
        ModelSelectionReceipt,
    };
    use crate::app_state::snapshot::AgentAvailability;

    fn catalog() -> ModelCatalog {
        ModelCatalog {
            default_selection: Some(ModelChoice {
                provider: "openai".into(),
                model: "gpt".into(),
                effort: Some("high".into()),
            }),
            groups: vec![ModelProvider {
                id: "openai".into(),
                name: "OpenAI".into(),
                models: vec![ModelEntry {
                    id: "gpt".into(),
                    name: "GPT".into(),
                    efforts: vec![ModelEffort {
                        id: "high".into(),
                        name: "High".into(),
                    }],
                    default_effort: "high".into(),
                }],
            }],
            failures: vec![],
            effect_scope: "session".into(),
            complete: true,
        }
    }

    fn choice() -> ModelChoice {
        ModelChoice {
            provider: "openai".into(),
            model: "gpt".into(),
            effort: Some("high".into()),
        }
    }

    #[test]
    fn scope_changes_clear_previous_projection() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("s1"));
        store.seed_catalog(catalog());
        assert!(store.snapshot().catalog.is_some());
        store.set_scope("host", Some("s2"));
        let snapshot = store.snapshot();
        assert!(snapshot.catalog.is_none());
        assert_eq!(snapshot.catalog_status, LoadStatus::Idle);
        assert_eq!(
            snapshot.session.as_ref().map(|s| s.session_id.as_str()),
            Some("s2")
        );
    }

    #[test]
    fn a_scope_change_clears_a_previous_create_result() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", None);
        let create_gen = store.begin_create("host");
        store.apply_create(
            create_gen,
            &handle(
                OnlineStatus::Succeeded,
                Some(receipt("READY", "created", false)),
            ),
        );
        assert_eq!(
            store.snapshot().create.session_id.as_deref(),
            Some("created")
        );

        store.set_scope("host", Some("other"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.create.status, MutationStatus::Idle);
        assert!(snapshot.create.session_id.is_none());
    }

    #[test]
    fn retained_create_survives_a_scope_change() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host-a", Some("s1"));
        let create_gen = store.begin_create("host-a");
        store.set_scope("host-b", Some("s2"));
        store.apply_create(
            create_gen,
            &handle(
                OnlineStatus::Succeeded,
                Some(receipt("READY", "created-on-a", false)),
            ),
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.host_id, "host-b");
        assert_eq!(snapshot.create.status, MutationStatus::Idle);
        assert!(snapshot.create.session_id.is_none());
        let retained = snapshot.retained_mutation.expect("retained create");
        assert_eq!(retained.kind, "create");
        assert_eq!(retained.mutation, RetainedMutationKind::Create);
        assert_eq!(retained.host_id, "host-a");
        assert_eq!(retained.session_id, "created-on-a");
    }

    #[test]
    fn retained_fork_survives_a_scope_change() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host-a", Some("parent"));
        let fork_gen = store.begin_fork("host-a");
        store.set_scope("host-b", Some("s2"));
        assert!(!store.apply_fork(
            fork_gen,
            &ForkOutcome {
                handle: handle(
                    OnlineStatus::Succeeded,
                    Some(receipt("READY", "child-on-a", false)),
                ),
                working_directory: Some("/work".into()),
                working_directory_error: None,
            },
        ));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.host_id, "host-b");
        assert_eq!(snapshot.fork.status, MutationStatus::Idle);
        assert!(snapshot.fork.child_session_id.is_none());
        let retained = snapshot.retained_mutation.expect("retained fork");
        assert_eq!(retained.kind, "fork");
        assert_eq!(retained.mutation, RetainedMutationKind::Fork);
        assert_eq!(retained.host_id, "host-a");
        assert_eq!(retained.session_id, "child-on-a");
    }

    #[test]
    fn a_superseded_create_cannot_retain_under_the_new_host() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host-a", Some("s1"));
        let first = store.begin_create("host-a");
        store.set_scope("host-b", Some("s2"));
        let second = store.begin_create("host-b");

        store.apply_create(
            first,
            &handle(
                OnlineStatus::Succeeded,
                Some(receipt("READY", "created-on-a", false)),
            ),
        );
        assert!(
            store.snapshot().retained_mutation.is_none(),
            "a superseded create must not retain its result under the newer Host"
        );

        store.apply_create(
            second,
            &handle(
                OnlineStatus::Succeeded,
                Some(receipt("READY", "created-on-b", false)),
            ),
        );
        let retained = store
            .snapshot()
            .retained_mutation
            .expect("the current create is retained");
        assert_eq!(retained.kind, "create");
        assert_eq!(retained.host_id, "host-b");
        assert_eq!(retained.session_id, "created-on-b");
    }

    #[test]
    fn a_superseded_fork_cannot_retain_under_the_new_host() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host-a", Some("s1"));
        let first = store.begin_fork("host-a");
        store.set_scope("host-b", Some("s2"));
        let second = store.begin_fork("host-b");

        assert!(!store.apply_fork(
            first,
            &ForkOutcome {
                handle: handle(
                    OnlineStatus::Succeeded,
                    Some(receipt("READY", "child-on-a", false)),
                ),
                working_directory: Some("/work".into()),
                working_directory_error: None,
            },
        ));
        assert!(
            store.snapshot().retained_mutation.is_none(),
            "a superseded fork must not retain its result under the newer Host"
        );

        assert!(store.apply_fork(
            second,
            &ForkOutcome {
                handle: handle(
                    OnlineStatus::Succeeded,
                    Some(receipt("READY", "child-on-b", false)),
                ),
                working_directory: Some("/work".into()),
                working_directory_error: None,
            },
        ));
        let retained = store
            .snapshot()
            .retained_mutation
            .expect("the current fork is retained");
        assert_eq!(retained.kind, "fork");
        assert_eq!(retained.host_id, "host-b");
        assert_eq!(retained.session_id, "child-on-b");
    }

    #[test]
    fn a_later_successful_create_replaces_the_retained_result() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host-a", Some("s1"));
        let first = store.begin_create("host-a");
        store.apply_create(
            first,
            &handle(
                OnlineStatus::Succeeded,
                Some(receipt("READY", "first", false)),
            ),
        );
        assert_eq!(
            store
                .snapshot()
                .retained_mutation
                .expect("first retained")
                .session_id,
            "first"
        );

        let second = store.begin_create("host-a");
        assert!(store.snapshot().retained_mutation.is_none());
        store.apply_create(
            second,
            &handle(
                OnlineStatus::Succeeded,
                Some(receipt("READY", "second", false)),
            ),
        );
        let retained = store.snapshot().retained_mutation.expect("second retained");
        assert_eq!(retained.kind, "create");
        assert_eq!(retained.host_id, "host-a");
        assert_eq!(retained.session_id, "second");
    }

    #[test]
    fn identity_reset_clears_the_retained_mutation() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host-a", Some("s1"));
        let create_gen = store.begin_create("host-a");
        store.apply_create(
            create_gen,
            &handle(
                OnlineStatus::Succeeded,
                Some(receipt("READY", "created", false)),
            ),
        );
        assert!(store.snapshot().retained_mutation.is_some());

        store.reset_identity();
        let snapshot = store.snapshot();
        assert!(snapshot.retained_mutation.is_none());
        assert_eq!(snapshot.create.status, MutationStatus::Idle);
    }

    #[test]
    fn removing_the_retained_host_clears_the_mutation() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host-a", Some("s1"));
        let create_gen = store.begin_create("host-a");
        store.apply_create(
            create_gen,
            &handle(
                OnlineStatus::Succeeded,
                Some(receipt("READY", "created", false)),
            ),
        );

        store.clear_hosts(&["host-b".to_owned()]);
        assert!(store.snapshot().retained_mutation.is_some());
        store.clear_hosts(&["host-a".to_owned()]);
        assert!(store.snapshot().retained_mutation.is_none());
    }

    #[test]
    fn inspection_slot_survives_scope_changes_and_unrelated_host_removal() {
        let mut store = SessionManagementStore::default();
        let inspected = SessionRef::new("host-b", "s1");
        store.set_scope("host-a", Some("active"));
        let details = store.begin_details(&inspected);
        store.apply_details(details, detail("host-b", "s1"));
        assert_eq!(
            store
                .snapshot()
                .inspection
                .expect("inspection")
                .details
                .expect("details")
                .session_id,
            "s1"
        );

        store.set_scope("host-a", Some("active-2"));
        assert!(
            store.snapshot().inspection.is_some(),
            "an active scope change must not clear the inspection slot"
        );

        store.clear_hosts(&["host-a".to_owned()]);
        let snapshot = store.snapshot();
        assert!(snapshot.session.is_none());
        assert_eq!(
            snapshot
                .inspection
                .expect("inspection on another Host")
                .session,
            inspected
        );
        assert!(snapshot.details.is_some());

        store.clear_hosts(&["host-b".to_owned()]);
        let snapshot = store.snapshot();
        assert!(snapshot.inspection.is_none());
        assert!(snapshot.details.is_none());
    }

    #[test]
    fn same_scope_is_idempotent() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("s1"));
        let revision = store.revision();
        store.set_scope("host", Some("s1"));
        assert_eq!(store.revision(), revision);
        assert_eq!(store.scope.host_id, "host");
        assert_eq!(store.scope.ref_of().expect("ref").session_id, "s1");
    }

    #[test]
    fn catalog_failure_keeps_the_picker_empty_but_reports_state() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("s1"));
        let generation = store.begin_catalog();
        store.fail_catalog(generation, AppError::from_code("unsupported_capability"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.catalog_status, LoadStatus::Failed);
        assert!(snapshot.catalog.is_none());
        assert_eq!(
            snapshot.catalog_error.expect("error").code,
            crate::app_state::error::ErrorCode::Unsupported
        );
    }

    #[test]
    fn catalog_failure_after_a_cached_load_keeps_the_picker_but_surfaces_the_error() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("s1"));
        let generation = store.begin_catalog();
        store.apply_catalog(generation, catalog());
        assert!(store.snapshot().picker.is_some());

        let generation = store.begin_catalog();
        store.fail_catalog(generation, AppError::from_code("unsupported_capability"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.catalog_status, LoadStatus::Failed);
        assert_eq!(
            snapshot.catalog_error.as_ref().map(|error| error.code),
            Some(crate::app_state::error::ErrorCode::Unsupported)
        );
        assert!(
            snapshot.catalog.is_some(),
            "offline display keeps the last cached catalog"
        );
        let picker = snapshot.picker.expect("cached picker remains available");
        assert!(!picker.stale);
        assert!(!picker.groups.is_empty());

        // A later successful live read clears the terminal failure.
        let generation = store.begin_catalog();
        store.apply_catalog(generation, catalog());
        let snapshot = store.snapshot();
        assert_eq!(snapshot.catalog_status, LoadStatus::Ready);
        assert!(snapshot.catalog_error.is_none());
        assert!(snapshot.picker.is_some());
    }

    #[test]
    fn explicit_catalog_validation_closes_unfenced_agent_drift() {
        let mut store = SessionManagementStore::default();
        let session = SessionRef::new("host", "s1");
        store.set_scope("host", Some("s1"));
        let generation = store.begin_catalog();
        // The resolver may record a mapping without invalidating the fence
        // (None -> A does not look like a reassignment). The explicit apply
        // gate still sees expected `None` versus current `agent-a`.
        store.record_session_agent("host", "s1", "agent-a");
        assert!(!store.catalog_generation_is_current(&session, true, generation, None));
        store.apply_catalog(generation, catalog());
        let snapshot = store.snapshot();
        assert!(snapshot.catalog.is_none());
        assert_eq!(snapshot.catalog_status, LoadStatus::Idle);

        // A new generation that explicitly expects the current Agent passes.
        let generation = store.begin_catalog();
        assert!(store.catalog_generation_is_current(&session, true, generation, Some("agent-a")));
        store.apply_catalog(generation, catalog());
        assert!(store.snapshot().catalog.is_some());

        // A mismatch on our own current target closes the generation and
        // clears the projection instead of letting a late catalog render.
        let generation = store.begin_catalog();
        assert!(!store.catalog_generation_is_current(&session, true, generation, Some("agent-b")));
        store.apply_catalog(generation, catalog());
        let snapshot = store.snapshot();
        assert!(snapshot.catalog.is_none());
        assert_eq!(snapshot.catalog_status, LoadStatus::Idle);
    }

    #[test]
    fn explicit_catalog_validation_for_an_older_target_keeps_the_newer_fence() {
        let mut store = SessionManagementStore::default();
        let older = SessionRef::new("host", "older");
        let newer = SessionRef::new("host", "newer");
        let older_generation = store.begin_inspection_catalog(&older);
        let newer_generation = store.begin_inspection_catalog(&newer);
        assert!(!store.catalog_generation_is_current(&older, false, older_generation, None));
        assert!(store.catalog_generation_is_current(&newer, false, newer_generation, None));
        store.apply_inspection_catalog(newer_generation, catalog());
        assert!(store
            .snapshot()
            .inspection
            .expect("inspection")
            .catalog
            .is_some());
    }

    #[test]
    fn selection_requires_a_contained_choice() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("s1"));
        store.seed_catalog(catalog());
        assert!(store.contains(&choice()));
        store.begin_selection(&choice(), false);
        assert!(store.snapshot().picker.expect("picker").stale);
        let selection_gen = store.begin_selection(&choice(), true);
        store.apply_selection(
            selection_gen,
            &ModelSelectionReceipt {
                selected: Some(choice()),
                effect_scope: "session".into(),
                default_persistence: "persisted".into(),
            },
            &handle(OnlineStatus::Succeeded, None),
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.selection.status, MutationStatus::Confirmed);
        assert_eq!(
            snapshot.selection.default_persistence.as_deref(),
            Some("persisted")
        );
        assert_eq!(
            snapshot
                .picker
                .expect("picker")
                .effective
                .expect("badge")
                .effort
                .as_deref(),
            Some("high")
        );
    }

    #[test]
    fn uncertain_selection_is_distinct_from_failure() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("s1"));
        store.seed_catalog(catalog());
        let selection_gen = store.begin_selection(&choice(), true);
        store.fail_selection(selection_gen, AppError::from_code("unknown"));
        assert_eq!(store.snapshot().selection.status, MutationStatus::Uncertain);
        store.clear_stale();
        assert!(!store.snapshot().picker.expect("picker").stale);
    }

    #[test]
    fn stale_selection_can_be_cleared() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("s1"));
        store.seed_catalog(catalog());
        store.begin_selection(&choice(), false);
        store.clear_stale();
        let snapshot = store.snapshot();
        assert!(!snapshot.picker.expect("picker").stale);
        assert_eq!(snapshot.selection.status, MutationStatus::Idle);
    }

    fn receipt(disposition: &str, session_id: &str, retryable: bool) -> LifecycleReceipt {
        LifecycleReceipt {
            session_id: session_id.into(),
            parent_session_id: None,
            operation: "create".into(),
            disposition: disposition.into(),
            warning_code: None,
            operation_id: None,
            phase: None,
            reason_code: None,
            retryable,
            reconcile_mode: None,
            reconcile_key: None,
            warning_detail: None,
            session: None,
        }
    }

    fn handle(status: OnlineStatus, receipt: Option<LifecycleReceipt>) -> CommandHandle {
        CommandHandle {
            request_id: "r".into(),
            command_id: "c".into(),
            status,
            message_id: None,
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: receipt,
            question_receipt: None,
        }
    }

    #[test]
    fn create_requires_a_confirmed_lifecycle_identity() {
        let mut store = SessionManagementStore::default();
        let create_gen = store.begin_create("host");
        store.apply_create(
            create_gen,
            &handle(
                OnlineStatus::Succeeded,
                Some(receipt("READY", "new-session", false)),
            ),
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.create.status, MutationStatus::Confirmed);
        assert_eq!(snapshot.create.session_id.as_deref(), Some("new-session"));

        let create_gen = store.begin_create("host");
        store.apply_create(
            create_gen,
            &handle(OnlineStatus::Succeeded, Some(receipt("FAILED", "", false))),
        );
        let snapshot = store.snapshot();
        assert!(snapshot.create.session_id.is_none());
        assert_eq!(snapshot.create.status, MutationStatus::Failed);
        assert!(snapshot.create.error.is_some());
    }

    #[test]
    fn failed_create_carries_retryability() {
        let mut store = SessionManagementStore::default();
        let create_gen = store.begin_create("host");
        store.fail_create(create_gen, AppError::from_code("host_offline"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.create.status, MutationStatus::Failed);
        assert!(snapshot.create.retryable);
        assert!(snapshot.create.error.is_some());
    }

    #[test]
    fn details_agents_and_create_support_keep_independent_load_states() {
        let mut store = SessionManagementStore::default();
        let inspected = SessionRef::new("host", "s1");
        let details_gen = store.begin_details(&inspected);
        store.fail_details(details_gen, AppError::from_code("host_offline"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.details_status, LoadStatus::Failed);
        assert!(snapshot.details.is_none());
        assert_eq!(
            snapshot.host_id, "",
            "details inspection must not bind the active management scope"
        );
        let inspection = snapshot.inspection.expect("inspection projection");
        assert_eq!(inspection.session, inspected);
        assert_eq!(inspection.details_status, LoadStatus::Failed);

        let agents = store.begin_agents("host");
        store.fail_agents(agents, "host", AppError::from_code("unavailable"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.agents_status, LoadStatus::Failed);
        assert!(!snapshot.can_create);
        assert_eq!(snapshot.agents_host_id, "host");

        let support = store.begin_create_support("host");
        store.apply_create_support(support, "host", true);
        let agents = store.begin_agents("host");
        store.apply_agents(
            agents,
            "host",
            vec![AppSessionAgent {
                agent_id: "a1".into(),
                product: "dsh".into(),
                name: "DSH".into(),
                profile: "default".into(),
                status: "online".into(),
                availability: "online".into(),
                availability_kind: AgentAvailability::Online,
                conflict: false,
                checked: true,
                sessions: 1,
                clients: 1,
                last_seen_unix_ms: 1,
                current_instance_id: None,
                store_scope: "shared".into(),
                capabilities: crate::app_state::snapshot::AppSessionCapabilities::from(
                    catalog_capabilities(),
                ),
            }],
        );
        let snapshot = store.snapshot();
        assert!(snapshot.can_create);
        assert_eq!(snapshot.agents[0].availability, "online");
        assert_eq!(
            snapshot.agents[0].availability_kind,
            AgentAvailability::Online
        );
    }

    #[test]
    fn late_catalog_and_session_model_do_not_replace_the_new_scope() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("a"));
        let cat_a = store.begin_catalog();
        let model_a = store.begin_session_model();
        let details_a = store.begin_details(&SessionRef::new("host", "a"));
        store.set_scope("host", Some("b"));
        let _details_b = store.begin_details(&SessionRef::new("host", "b"));

        // Late failures from the previous scope must be ignored too.
        store.fail_catalog(cat_a, AppError::from_code("timeout"));
        store.fail_session_model(model_a, AppError::from_code("timeout"));
        store.fail_details(details_a, AppError::from_code("timeout"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.catalog_status, LoadStatus::Idle);
        assert_eq!(snapshot.session_model_status, LoadStatus::Idle);
        assert_eq!(snapshot.details_status, LoadStatus::Loading);

        // Even after the new scope starts its own reads, the previous scope's
        // late success or failure must not overwrite the active request.
        let cat_b = store.begin_catalog();
        let model_b = store.begin_session_model();
        store.apply_catalog(cat_a, catalog());
        store.fail_catalog(cat_a, AppError::from_code("timeout"));
        store.apply_session_model(
            model_a,
            crate::api::SessionModel {
                pending: None,
                last_used: None,
                default_selection: None,
                default_is_fallback: false,
                next: Some(choice()),
                pending_known: true,
            },
        );
        store.fail_session_model(model_a, AppError::from_code("timeout"));
        let snapshot = store.snapshot();
        assert!(snapshot.catalog.is_none());
        assert_eq!(snapshot.catalog_status, LoadStatus::Loading);
        assert!(snapshot.session_model.is_none());
        assert_eq!(snapshot.session_model_status, LoadStatus::Loading);

        // Overlapping reads for the same scope are also generation-fenced.
        let cat_b2 = store.begin_catalog();
        let model_b2 = store.begin_session_model();
        store.apply_catalog(cat_b, catalog());
        store.apply_session_model(
            model_b,
            crate::api::SessionModel {
                pending: None,
                last_used: None,
                default_selection: None,
                default_is_fallback: false,
                next: Some(choice()),
                pending_known: true,
            },
        );
        assert!(store.snapshot().catalog.is_none());
        assert!(store.snapshot().session_model.is_none());

        store.apply_catalog(cat_b2, catalog());
        store.apply_session_model(
            model_b2,
            crate::api::SessionModel {
                pending: None,
                last_used: None,
                default_selection: None,
                default_is_fallback: false,
                next: Some(choice()),
                pending_known: true,
            },
        );
        let snapshot = store.snapshot();
        assert!(snapshot.catalog.is_some());
        assert_eq!(snapshot.catalog_status, LoadStatus::Ready);
        assert!(snapshot.session_model.is_some());
        assert_eq!(snapshot.session_model_status, LoadStatus::Ready);
    }

    #[test]
    fn switching_agent_hosts_drops_the_previous_rows_and_support() {
        let mut store = SessionManagementStore::default();
        let agents_a = store.begin_agents("host-a");
        let support_a = store.begin_create_support("host-a");
        store.apply_create_support(support_a, "host-a", true);
        store.apply_agents(agents_a, "host-a", vec![agent("a1")]);
        assert!(store.snapshot().can_create);

        let agents_b = store.begin_agents("host-b");
        let snapshot = store.snapshot();
        assert_eq!(snapshot.agents_host_id, "host-b");
        assert!(snapshot.agents.is_empty());
        assert!(!snapshot.can_create);

        // A late response for the previous host must not rebind the projection.
        store.apply_agents(agents_a, "host-a", vec![agent("a1")]);
        store.apply_create_support(support_a, "host-a", true);
        let snapshot = store.snapshot();
        assert_eq!(snapshot.agents_host_id, "host-b");
        assert!(snapshot.agents.is_empty());
        assert!(!snapshot.can_create);

        let support_b = store.begin_create_support("host-b");
        store.apply_agents(agents_b, "host-b", vec![agent("b1")]);
        store.apply_create_support(support_b, "host-b", true);
        let snapshot = store.snapshot();
        assert_eq!(snapshot.agents_host_id, "host-b");
        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].agent_id, "b1");
        assert!(snapshot.can_create);
    }

    #[test]
    fn late_session_details_do_not_replace_the_new_scope() {
        let mut store = SessionManagementStore::default();
        let gen_a = store.begin_details(&SessionRef::new("host", "a"));
        let gen_b = store.begin_details(&SessionRef::new("host", "b"));
        store.apply_details(gen_a, detail("host", "a"));
        store.fail_details(gen_a, AppError::from_code("timeout"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.details_status, LoadStatus::Loading);
        assert!(snapshot.details.is_none());
        assert!(snapshot.details_error.is_none());

        store.apply_details(gen_b, detail("host", "b"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.details_status, LoadStatus::Ready);
        assert_eq!(snapshot.details.expect("details").session_id.as_str(), "b");
    }

    fn detail(host: &str, session: &str) -> AppSessionDetail {
        AppSessionDetail {
            host_id: host.into(),
            session_id: session.into(),
            title: format!("session {session}"),
            cwd: "/work".into(),
            created_at_unix_ms: 1,
            updated_at_unix_ms: 2,
            running: false,
            agent_available: true,
            blank: false,
            parent_session_id: String::new(),
            origin: "local".into(),
            instance_id: "agent".into(),
            history_cursor: String::new(),
            queued_prompts: 0,
            capabilities: None,
            can_fork: false,
        }
    }

    fn agent(id: &str) -> AppSessionAgent {
        AppSessionAgent {
            agent_id: id.into(),
            product: "dsh".into(),
            name: "DSH".into(),
            profile: "default".into(),
            status: "online".into(),
            availability: "online".into(),
            availability_kind: AgentAvailability::Online,
            conflict: false,
            checked: true,
            sessions: 1,
            clients: 1,
            last_seen_unix_ms: 1,
            current_instance_id: None,
            store_scope: "shared".into(),
            capabilities: crate::app_state::snapshot::AppSessionCapabilities::from(
                catalog_capabilities(),
            ),
        }
    }

    fn catalog_capabilities() -> crate::api::SessionCapabilities {
        crate::api::SessionCapabilities {
            history: true,
            resumable_history: true,
            live_text: true,
            interrupt: true,
            approvals: true,
            live_reasoning: true,
            tool_activity: true,
            conversation_notices: true,
            attachments: true,
            history_page: true,
            history_exact: true,
            send_followup: true,
            delivery_modes: vec!["enqueue_after_run".into()],
            model_selection: true,
            model_catalog: true,
            model_read: true,
            pending_queue_read: true,
            pending_queue_edit: true,
            pending_queue_remove: true,
            pending_queue_steer: true,
            questions_read: true,
            questions_answer_open: true,
            questions_answer_continued: true,
            session_fork: true,
            session_create: true,
        }
    }

    #[test]
    fn a_failed_child_read_keeps_the_confirmed_fork() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("parent"));
        let fork_gen = store.begin_fork("host");
        assert!(store.apply_fork(
            fork_gen,
            &ForkOutcome {
                handle: handle(
                    OnlineStatus::Succeeded,
                    Some(receipt("READY", "child", false)),
                ),
                working_directory: Some("/work".into()),
                working_directory_error: None,
            },
        ));
        store.fail_fork_child(fork_gen, AppError::from_code("not_found"));
        let fork = store.snapshot().fork;
        assert_eq!(fork.child_session_id.as_deref(), Some("child"));
        assert_eq!(
            fork.child_error.expect("child error").code,
            crate::app_state::error::ErrorCode::NotFound
        );
        assert!(fork.child.is_none());
        assert_eq!(fork.disposition.as_deref(), Some("READY"));
    }

    #[test]
    fn selection_projects_the_receipt_and_persistence_policy() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("s1"));
        let mut command = handle(OnlineStatus::Succeeded, None);
        command.command_id = "c1".into();
        let selection_gen = store.begin_selection(&choice(), true);
        store.apply_selection(
            selection_gen,
            &ModelSelectionReceipt {
                selected: Some(choice()),
                effect_scope: "session_and_source_default_attempt".into(),
                default_persistence: "persisted".into(),
            },
            &command,
        );
        let selection = store.snapshot().selection;
        assert_eq!(
            selection.effect_scope.as_deref(),
            Some("session_and_source_default_attempt")
        );
        assert!(selection.default_persistence_confirmed);
        assert!(selection.submitted);
        assert!(selection.command.expect("command").command_id.is_some());
    }

    fn session_model(next: ModelChoice) -> SessionModel {
        SessionModel {
            pending: None,
            last_used: None,
            default_selection: None,
            default_is_fallback: false,
            next: Some(next),
            pending_known: true,
        }
    }

    fn selection_handle() -> CommandHandle {
        let mut command = handle(OnlineStatus::Succeeded, None);
        command.command_id = "cmd-selection".into();
        command.model_selection = Some(ModelSelectionReceipt {
            selected: Some(choice()),
            effect_scope: "session".into(),
            default_persistence: "persisted".into(),
        });
        command
    }

    #[test]
    fn confirm_selection_fences_a_passive_model_read_started_while_selecting() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("s1"));
        store.seed_catalog(catalog());
        let selection_gen = store.begin_selection(&choice(), true);
        // A catalog load starts a passive read while the selection is in flight.
        let passive_read = store.prepare_session_model_read();
        let read_back = store
            .confirm_selection(selection_gen, &selection_handle())
            .expect("selection is current");
        store.apply_session_model(read_back, session_model(choice()));

        let snapshot = store.snapshot();
        assert_eq!(snapshot.selection.status, MutationStatus::Confirmed);
        assert_eq!(
            snapshot
                .session_model
                .as_ref()
                .and_then(|model| model.next.as_ref())
                .and_then(|next| next.effort.as_deref()),
            Some("high")
        );
        assert_eq!(
            snapshot
                .picker
                .as_ref()
                .and_then(|picker| picker.effective.as_ref())
                .and_then(|effective| effective.effort.as_deref()),
            Some("high")
        );

        // The read started before confirmation must not overwrite the read-back.
        let stale_choice = ModelChoice {
            provider: "openai".into(),
            model: "gpt".into(),
            effort: Some("low".into()),
        };
        store.apply_session_model(passive_read, session_model(stale_choice));
        let snapshot = store.snapshot();
        assert_eq!(
            snapshot
                .session_model
                .as_ref()
                .and_then(|model| model.next.as_ref())
                .and_then(|next| next.effort.as_deref()),
            Some("high")
        );
        assert_eq!(
            snapshot
                .effective_model
                .as_ref()
                .and_then(|effective| effective.effort.as_deref()),
            Some("high")
        );
        assert_eq!(
            snapshot
                .picker
                .as_ref()
                .and_then(|picker| picker.effective.as_ref())
                .and_then(|effective| effective.effort.as_deref()),
            Some("high")
        );
    }

    #[test]
    fn confirm_selection_returns_none_when_superseded_or_scope_changed() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host-a", Some("s1"));
        store.seed_catalog(catalog());
        let first = store.begin_selection(&choice(), true);
        let second = store.begin_selection(&choice(), true);
        assert!(store
            .confirm_selection(first, &selection_handle())
            .is_none());
        assert_eq!(
            store.snapshot().selection.status,
            MutationStatus::Submitting,
            "a superseded selection must not project its receipt"
        );
        assert!(store
            .confirm_selection(second, &selection_handle())
            .is_some());
        assert_eq!(store.snapshot().selection.status, MutationStatus::Confirmed);

        let before_switch = store.begin_selection(&choice(), true);
        store.set_scope("host-b", Some("s2"));
        assert!(store
            .confirm_selection(before_switch, &selection_handle())
            .is_none());
        assert_eq!(store.snapshot().selection.status, MutationStatus::Idle);

        // Returning to the original scope mints new fences; the old token stays dead,
        // while the previously confirmed model for host-a/s1 is restored from cache.
        let across_round_trip = store.begin_selection(&choice(), true);
        store.set_scope("host-a", Some("s1"));
        assert!(store
            .confirm_selection(across_round_trip, &selection_handle())
            .is_none());
        assert_eq!(store.snapshot().selection.status, MutationStatus::Idle);
        assert_eq!(
            store
                .snapshot()
                .session_model
                .as_ref()
                .and_then(|model| model.next.as_ref())
                .map(|next| (next.provider.as_str(), next.model.as_str())),
            Some(("openai", "gpt"))
        );
    }

    #[test]
    fn fork_failure_and_unknown_dispositions_are_not_confirmed() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("parent"));
        let fork_gen = store.begin_fork("host");
        let mut failed = receipt("FAILED", "", false);
        failed.operation = "fork".into();
        failed.reason_code = Some("SOURCE_NO_COMPLETE_TURN".into());
        assert!(store.apply_fork(
            fork_gen,
            &ForkOutcome {
                handle: handle(OnlineStatus::Succeeded, Some(failed)),
                working_directory: None,
                working_directory_error: None,
            },
        ));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.fork.status, MutationStatus::Failed);
        assert!(snapshot.fork.child_session_id.is_none());
        assert!(snapshot.fork.error.is_some());

        let fork_gen = store.begin_fork("host");
        let mut unknown = receipt("UNKNOWN", "", true);
        unknown.operation = "fork".into();
        unknown.reconcile_mode = Some("PARENT_SESSION_ID".into());
        assert!(store.apply_fork(
            fork_gen,
            &ForkOutcome {
                handle: handle(OnlineStatus::Succeeded, Some(unknown)),
                working_directory: None,
                working_directory_error: None,
            },
        ));
        assert_eq!(store.snapshot().fork.status, MutationStatus::Uncertain);
    }

    #[test]
    fn fork_reports_child_and_directory_errors_separately() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("parent"));
        let fork_gen = store.begin_fork("host");
        assert!(store.apply_fork(
            fork_gen,
            &ForkOutcome {
                handle: handle(
                    OnlineStatus::Succeeded,
                    Some(receipt("READY", "child", false)),
                ),
                working_directory: Some("/work".into()),
                working_directory_error: None,
            },
        ));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.fork.status, MutationStatus::Confirmed);
        assert_eq!(snapshot.fork.child_session_id.as_deref(), Some("child"));
        assert_eq!(snapshot.fork.working_directory.as_deref(), Some("/work"));

        assert!(store.apply_fork(
            fork_gen,
            &ForkOutcome {
                handle: handle(
                    OnlineStatus::Succeeded,
                    Some(receipt("READY", "child", false)),
                ),
                working_directory: None,
                working_directory_error: Some("not_found".into()),
            },
        ));
        assert_eq!(
            store
                .snapshot()
                .fork
                .working_directory_error
                .expect("error")
                .code,
            crate::app_state::error::ErrorCode::NotFound
        );
        store.fail_fork(fork_gen, AppError::from_code("conflict"));
        assert_eq!(store.snapshot().fork.status, MutationStatus::Failed);
    }

    #[test]
    fn late_create_fork_and_selection_do_not_project_into_new_scope() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host-a", Some("s1"));
        let sel_a = store.begin_selection(&choice(), true);
        let create_a = store.begin_create("host-a");
        let fork_a = store.begin_fork("host-a");

        store.set_scope("host-b", Some("s2"));

        let mut command = handle(OnlineStatus::Succeeded, None);
        command.model_selection = Some(ModelSelectionReceipt {
            selected: Some(choice()),
            effect_scope: "session".into(),
            default_persistence: "persisted".into(),
        });
        store.apply_selection_receipt(sel_a, &command);
        store.fail_selection(sel_a, AppError::from_code("timeout"));
        store.apply_create(
            create_a,
            &handle(
                OnlineStatus::Succeeded,
                Some(receipt("READY", "created-on-a", false)),
            ),
        );
        store.fail_create(create_a, AppError::from_code("timeout"));
        assert!(!store.apply_fork(
            fork_a,
            &ForkOutcome {
                handle: handle(
                    OnlineStatus::Succeeded,
                    Some(receipt("READY", "child-on-a", false)),
                ),
                working_directory: Some("/work".into()),
                working_directory_error: None,
            },
        ));
        store.apply_fork_child(fork_a, detail("host-a", "child-on-a"));
        store.fail_fork_child(fork_a, AppError::from_code("timeout"));
        store.fail_fork(fork_a, AppError::from_code("timeout"));

        let snapshot = store.snapshot();
        assert_eq!(snapshot.host_id, "host-b");
        assert_eq!(snapshot.selection.status, MutationStatus::Idle);
        assert!(snapshot.selection.error.is_none());
        assert_eq!(snapshot.create.status, MutationStatus::Idle);
        assert!(snapshot.create.session_id.is_none());
        assert_eq!(snapshot.fork.status, MutationStatus::Idle);
        assert!(snapshot.fork.child_session_id.is_none());
        assert!(snapshot.fork.child.is_none());
        assert!(snapshot.fork.child_error.is_none());
    }

    #[test]
    fn apply_catalog_clears_stale_selection_error() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("s1"));
        let generation = store.begin_catalog();
        store.apply_catalog(generation, catalog());
        store.begin_selection(&choice(), false);
        assert_eq!(store.snapshot().selection.status, MutationStatus::Failed);
        assert!(store.snapshot().picker.expect("picker").stale);

        let next = store.begin_catalog();
        store.apply_catalog(next, catalog());
        let snapshot = store.snapshot();
        assert_eq!(snapshot.selection.status, MutationStatus::Idle);
        assert!(snapshot.selection.error.is_none());
        assert!(!snapshot.picker.expect("picker").stale);
    }

    #[test]
    fn effective_model_projects_without_catalog_and_restores_from_cache() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("s1"));
        let model_gen = store.begin_session_model();
        store.apply_session_model(
            model_gen,
            SessionModel {
                pending: None,
                last_used: None,
                default_selection: None,
                default_is_fallback: false,
                next: Some(choice()),
                pending_known: true,
            },
        );
        let without_catalog = store.snapshot();
        assert!(without_catalog.picker.is_none());
        assert_eq!(
            without_catalog
                .effective_model
                .as_ref()
                .map(|view| view.model.as_str()),
            Some("gpt")
        );

        let cat_gen = store.begin_catalog();
        store.apply_catalog(cat_gen, catalog());
        store.set_scope("host", Some("s2"));
        assert!(store.snapshot().effective_model.is_none());
        assert!(store.snapshot().catalog.is_none());

        store.set_scope("host", Some("s1"));
        let restored = store.snapshot();
        assert_eq!(restored.catalog_status, LoadStatus::Ready);
        assert_eq!(restored.session_model_status, LoadStatus::Ready);
        assert_eq!(
            restored
                .effective_model
                .as_ref()
                .map(|view| view.model_name.as_str()),
            Some("GPT")
        );
    }

    #[test]
    fn catalog_cache_is_shared_across_sessions_of_same_agent() {
        let mut store = SessionManagementStore::default();
        store.record_session_agent("host", "s1", "agent-dsh");
        store.record_session_agent("host", "s2", "agent-dsh");
        store.record_session_agent("host", "s3", "agent-codex");

        store.set_scope("host", Some("s1"));
        let cat_token = store.begin_catalog();
        store.apply_catalog(cat_token, catalog());

        // Switching to another session on the same Agent reuses the catalog immediately.
        store.set_scope("host", Some("s2"));
        let s2 = store.snapshot();
        assert_eq!(s2.catalog_status, LoadStatus::Ready);
        assert!(s2.catalog.is_some());

        // Switching to a session on a different Agent does not borrow the wrong catalog.
        store.set_scope("host", Some("s3"));
        let s3 = store.snapshot();
        assert_eq!(s3.catalog_status, LoadStatus::Idle);
        assert!(s3.catalog.is_none());

        // Hydrating from persistent cache populates the active Agent's catalog.
        store.seed_agent_catalog("host", "agent-codex", catalog());
        let s3_hydrated = store.snapshot();
        assert_eq!(s3_hydrated.catalog_status, LoadStatus::Ready);
        assert!(s3_hydrated.catalog.is_some());
    }

    #[test]
    fn agent_reassignment_drops_stale_session_projection_and_restores_new_shared_catalog() {
        let catalog_a = catalog();
        let mut catalog_b = catalog();
        catalog_b.groups[0].id = "deepseek".into();
        catalog_b.groups[0].name = "DeepSeek".into();

        let mut store = SessionManagementStore::default();
        store.record_session_agent("host", "s1", "agent-a");
        store.record_session_agent("host", "s2", "agent-a");
        store.record_session_agent("host", "s3", "agent-b");

        // Cache Agent A's and session s1's live catalog/model.
        store.set_scope("host", Some("s1"));
        let cat_token = store.begin_catalog();
        store.apply_catalog(cat_token, catalog_a.clone());
        let model_token = store.begin_session_model();
        store.apply_session_model(model_token, session_model(choice()));

        // A same-Agent mapping update must not throw away the live projection.
        store.record_session_agent("host", "s1", "agent-a");
        let s1 = store.snapshot();
        assert_eq!(
            s1.catalog
                .as_ref()
                .map(|catalog| catalog.providers[0].id.as_str()),
            Some("openai")
        );
        assert_eq!(s1.catalog_status, LoadStatus::Ready);
        assert!(s1.session_model.is_some());

        // Cache Agent B's shared catalog through another B session, then
        // switch back to s1 so its per-session A catalog is restored.
        store.set_scope("host", Some("s3"));
        store.seed_agent_catalog("host", "agent-b", catalog_b.clone());
        let s3 = store.snapshot();
        assert_eq!(
            s3.catalog
                .as_ref()
                .map(|catalog| catalog.providers[0].id.as_str()),
            Some("deepseek")
        );
        store.set_scope("host", Some("s1"));
        assert_eq!(
            store
                .snapshot()
                .catalog
                .as_ref()
                .map(|catalog| catalog.providers[0].id.as_str()),
            Some("openai")
        );

        // Start in-flight loads before the mapping changes; their tokens must
        // be invalidated so a late A result cannot overwrite the new Agent.
        let stale_catalog = store.begin_catalog();
        let stale_model = store.begin_session_model();

        // Reassign s1 from Agent A to Agent B: stale s1 catalog/model and
        // fences are dropped and B's already-shared catalog is restored.
        store.record_session_agent("host", "s1", "agent-b");
        assert_eq!(store.agent_id_for("host", "s1").as_deref(), Some("agent-b"));
        let s1 = store.snapshot();
        assert_eq!(
            s1.catalog
                .as_ref()
                .map(|catalog| catalog.providers[0].id.as_str()),
            Some("deepseek")
        );
        assert_eq!(s1.catalog_status, LoadStatus::Ready);
        assert!(s1.session_model.is_none());
        assert_eq!(s1.session_model_status, LoadStatus::Idle);
        assert!(s1.selection.status == MutationStatus::Idle);
        // The old per-session A entry must not come back on scope switching.
        store.set_scope("host", Some("s2"));
        assert_eq!(
            store
                .snapshot()
                .catalog
                .as_ref()
                .map(|catalog| catalog.providers[0].id.as_str()),
            Some("openai"),
            "Agent A's shared catalog still serves its other session"
        );
        store.set_scope("host", Some("s1"));
        assert_eq!(
            store
                .snapshot()
                .catalog
                .as_ref()
                .map(|catalog| catalog.providers[0].id.as_str()),
            Some("deepseek")
        );

        // A late result from the invalidated A load is ignored.
        store.apply_catalog(stale_catalog, catalog_a.clone());
        store.apply_session_model(stale_model, session_model(choice()));
        let s1 = store.snapshot();
        assert_eq!(
            s1.catalog
                .as_ref()
                .map(|catalog| catalog.providers[0].id.as_str()),
            Some("deepseek")
        );
        assert!(s1.session_model.is_none());
    }

    #[test]
    fn agent_reassignment_invalidates_matching_inspection_projection() {
        let catalog_a = catalog();
        let mut catalog_b = catalog();
        catalog_b.groups[0].id = "deepseek".into();
        catalog_b.groups[0].name = "DeepSeek".into();

        let mut store = SessionManagementStore::default();
        store.record_session_agent("host", "s1", "agent-a");
        store.record_session_agent("host", "s2", "agent-b");
        // Cache B's shared catalog on the active s2 scope.
        store.set_scope("host", Some("s2"));
        let cat_token = store.begin_catalog();
        store.apply_catalog(cat_token, catalog_b.clone());

        // Inspect s1, currently Agent A, with its own catalog and model.
        let inspected = SessionRef::new("host", "s1");
        let inspect_cat = store.begin_inspection_catalog(&inspected);
        store.apply_inspection_catalog(inspect_cat, catalog_a.clone());
        let inspect_model = store.begin_inspection_session_model(&inspected);
        store.apply_inspection_session_model(inspect_model, session_model(choice()));
        let before = store.snapshot().inspection.expect("inspection");
        assert_eq!(
            before
                .catalog
                .as_ref()
                .map(|catalog| catalog.providers[0].id.as_str()),
            Some("openai")
        );
        assert!(before.session_model.is_some());
        let stale_catalog = store.begin_inspection_catalog(&inspected);
        let stale_model = store.begin_inspection_session_model(&inspected);

        store.record_session_agent("host", "s1", "agent-b");
        assert_eq!(store.agent_id_for("host", "s1").as_deref(), Some("agent-b"));
        let after = store.snapshot().inspection.expect("inspection");
        assert_eq!(
            after
                .catalog
                .as_ref()
                .map(|catalog| catalog.providers[0].id.as_str()),
            Some("deepseek")
        );
        assert_eq!(after.catalog_status, LoadStatus::Ready);
        assert!(after.session_model.is_none());
        assert_eq!(after.session_model_status, LoadStatus::Idle);
        assert!(after.selection.status == MutationStatus::Idle);
        store.apply_inspection_catalog(stale_catalog, catalog_a.clone());
        store.apply_inspection_session_model(stale_model, session_model(choice()));
        let after = store.snapshot().inspection.expect("inspection");
        assert_eq!(
            after
                .catalog
                .as_ref()
                .map(|catalog| catalog.providers[0].id.as_str()),
            Some("deepseek")
        );
        assert!(after.session_model.is_none());
    }

    #[test]
    fn removing_a_host_drops_its_agent_mapping_and_shared_catalogs() {
        let mut store = SessionManagementStore::default();
        store.record_session_agent("host-a", "s1", "agent-a");
        store.record_session_agent("host-b", "s2", "agent-b");
        store.set_scope("host-a", Some("s1"));
        let token = store.begin_catalog();
        store.apply_catalog(token, catalog());
        store.set_scope("host-b", Some("s2"));
        let token = store.begin_catalog();
        store.apply_catalog(token, catalog());

        store.clear_hosts(&["host-a".to_owned()]);
        assert!(store.agent_id_for("host-a", "s1").is_none());
        assert_eq!(
            store.agent_id_for("host-b", "s2").as_deref(),
            Some("agent-b")
        );
        assert!(store.snapshot().catalog.is_some());

        store.set_scope("host-a", Some("s1"));
        assert!(
            store.snapshot().catalog.is_none(),
            "a removed host must not restore a cached per-session catalog"
        );
    }

    #[test]
    fn forgetting_an_unmapped_session_clears_projection_and_fences() {
        let mut store = SessionManagementStore::default();
        store.record_session_agent("host", "s1", "agent-a");
        store.record_session_agent("host", "s2", "agent-a");
        store.set_scope("host", Some("s1"));
        let token = store.begin_catalog();
        store.apply_catalog(token, catalog());
        let token = store.begin_session_model();
        store.apply_session_model(token, session_model(choice()));
        let stale_catalog = store.begin_catalog();
        let stale_model = store.begin_session_model();

        assert!(store.forget_session_agent("host", "s1"));
        assert!(store.agent_id_for("host", "s1").is_none());
        let snapshot = store.snapshot();
        assert!(snapshot.catalog.is_none());
        assert_eq!(snapshot.catalog_status, LoadStatus::Idle);
        assert!(snapshot.session_model.is_none());
        assert_eq!(snapshot.session_model_status, LoadStatus::Idle);
        assert!(snapshot.selection.status == MutationStatus::Idle);

        store.apply_catalog(stale_catalog, catalog());
        store.apply_session_model(stale_model, session_model(choice()));
        let snapshot = store.snapshot();
        assert!(snapshot.catalog.is_none());
        assert!(snapshot.session_model.is_none());

        store.set_scope("host", Some("s2"));
        assert!(
            store.snapshot().catalog.is_some(),
            "Agent A's shared catalog still serves another A session"
        );
        store.set_scope("host", Some("s1"));
        assert!(
            store.snapshot().catalog.is_none(),
            "the forgotten per-session catalog must not return on scope switch"
        );
    }

    #[test]
    fn forgetting_an_unmapped_inspection_session_clears_projection_and_fences() {
        let mut store = SessionManagementStore::default();
        store.record_session_agent("host", "s1", "agent-a");
        store.record_session_agent("host", "s2", "agent-a");
        store.set_scope("host", Some("s2"));
        let token = store.begin_catalog();
        store.apply_catalog(token, catalog());
        let inspected = SessionRef::new("host", "s1");
        let token = store.begin_inspection_catalog(&inspected);
        store.apply_inspection_catalog(token, catalog());
        let token = store.begin_inspection_session_model(&inspected);
        store.apply_inspection_session_model(token, session_model(choice()));
        let stale_catalog = store.begin_inspection_catalog(&inspected);
        let stale_model = store.begin_inspection_session_model(&inspected);

        assert!(store.forget_session_agent("host", "s1"));
        let inspection = store.snapshot().inspection.expect("inspection");
        assert!(inspection.catalog.is_none());
        assert_eq!(inspection.catalog_status, LoadStatus::Idle);
        assert!(inspection.session_model.is_none());
        assert_eq!(inspection.session_model_status, LoadStatus::Idle);
        assert!(inspection.selection.status == MutationStatus::Idle);

        store.apply_inspection_catalog(stale_catalog, catalog());
        store.apply_inspection_session_model(stale_model, session_model(choice()));
        let inspection = store.snapshot().inspection.expect("inspection");
        assert!(inspection.catalog.is_none());
        assert!(inspection.session_model.is_none());
    }

    #[test]
    fn model_badge_state_distinguishes_loading_known_unselected_and_failed() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("s1"));
        assert_eq!(
            store.snapshot().model_badge_state,
            ModelBadgeState::Loading,
            "idle session before initial fetch must report Loading, not Unselected"
        );

        let token = store.begin_session_model();
        assert_eq!(store.snapshot().model_badge_state, ModelBadgeState::Loading);

        store.fail_session_model(token, AppError::new(crate::app_state::ErrorCode::Timeout));
        assert_eq!(store.snapshot().model_badge_state, ModelBadgeState::Failed);

        let token = store.begin_session_model();
        store.apply_session_model(
            token,
            SessionModel {
                pending: None,
                last_used: None,
                default_selection: None,
                default_is_fallback: false,
                next: None,
                pending_known: true,
            },
        );
        assert_eq!(
            store.snapshot().model_badge_state,
            ModelBadgeState::Unselected,
            "settled empty session model reports Unselected"
        );

        let token = store.begin_session_model();
        store.apply_session_model(token, session_model(choice()));
        assert_eq!(store.snapshot().model_badge_state, ModelBadgeState::Known);

        // Even if a subsequent refresh fails, a known model stays Known.
        let token = store.begin_session_model();
        store.fail_session_model(token, AppError::new(crate::app_state::ErrorCode::Timeout));
        assert_eq!(store.snapshot().model_badge_state, ModelBadgeState::Known);
    }

    #[test]
    fn seed_cached_session_model_hydrates_without_overwriting_live_model() {
        let mut store = SessionManagementStore::default();
        store.set_scope("host", Some("s1"));
        store.seed_cached_session_model("", "s1", session_model(choice()));
        assert!(store.snapshot().effective_model.is_none());

        store.seed_cached_session_model("host", "s1", session_model(choice()));
        let snap = store.snapshot();
        assert_eq!(snap.model_badge_state, ModelBadgeState::Known);
        assert_eq!(
            snap.effective_model.as_ref().map(|m| m.model.as_str()),
            Some("gpt")
        );
        assert!(store.cached_session_model("host", "s1").is_some());

        let other = ModelChoice {
            provider: "anthropic".into(),
            model: "claude-sonnet".into(),
            effort: None,
        };
        store.seed_cached_session_model("host", "s1", session_model(other.clone()));
        assert_eq!(
            store
                .snapshot()
                .effective_model
                .as_ref()
                .map(|m| m.model.as_str()),
            Some("gpt"),
            "cached hydration must not overwrite an already-populated model"
        );

        let inspected = SessionRef::new("host", "s2");
        let _ = store.begin_details(&inspected);
        store.seed_cached_session_model("host", "s2", session_model(other));
        let inspection = store.snapshot().inspection.expect("inspection");
        assert_eq!(inspection.model_badge_state, ModelBadgeState::Known);
        assert_eq!(
            inspection
                .effective_model
                .as_ref()
                .map(|m| m.model.as_str()),
            Some("claude-sonnet")
        );
    }
}
