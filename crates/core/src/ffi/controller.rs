//! UniFFI facade for the cross-platform application state machine.
//!
//! [`MobileAppController`] is the object both mobile platforms own: it opens
//! Core, dispatches one user intent, reads immutable store snapshots and
//! forwards the two update channels (structural snapshots and live deltas). No
//! business rule is re-implemented here; every decision stays in
//! [`crate::app_state`].
//!
//! Constructors collapse to one production [`MobileAppController::open`] plus
//! the deterministic [`MobileAppController::scenario`] and
//! [`MobileAppController::fixture`] paths used by Debug builds, previews and
//! tests.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::api::Core;
use crate::app_state::{
    self as state, AppAction, AppController, LiveDelta, StoreScope, StoreSnapshot,
};

use super::diagnostics::DiagnosticContext;
use super::runtime::RuntimeHost;
use super::secret::{MemorySecretStore, SecretStore, SecretStoreAdapter};
use super::FfiError;
use crate::api::SecretStore as CoreSecretStore;

/// Bound on an app-supplied config path.
const MAX_PATH_BYTES: usize = 4096;
/// Bound on an app-supplied platform trust bundle. A real platform store is far
/// smaller; this only rejects absurd input before parsing.
const MAX_CA_PEM_BYTES: usize = 4 * 1024 * 1024;
/// Request/response budget for one dispatched intent.
const DISPATCH_TIMEOUT: Duration = Duration::from_secs(60);
/// Read budget for one persisted draft.
const DRAFT_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on an app-supplied invitation link. Matches the Core parser bound.
const MAX_INVITATION_BYTES: usize = 8192;

/// Reject an unusable platform trust bundle before it reaches Core. A real
/// platform store is far smaller than the bound; the check only stops absurd or
/// empty input, while Core still validates the anchors when it opens a
/// transport.
fn platform_trust_pem(pem: Vec<u8>) -> Result<Vec<u8>, FfiError> {
    if pem.is_empty() || pem.len() > MAX_CA_PEM_BYTES {
        return Err(FfiError::invalid_input());
    }
    Ok(pem)
}

/// Receives controller events on the binding's dispatch thread.
///
/// Implementations must be cheap: they run on the Rust runtime thread that
/// completed the dispatch. A Swift or Kotlin implementation hops to its UI
/// thread.
#[uniffi::export(with_foreign)]
pub trait AppStateObserver: Send + Sync {
    /// A structural store update.
    fn on_snapshot(&self, snapshot: StoreSnapshot);
    /// A high-frequency delta.
    fn on_delta(&self, delta: LiveDelta);
}

struct ObserverBridge(Arc<dyn AppStateObserver>);

impl state::AppObserver for ObserverBridge {
    fn on_event(&self, event: state::AppEvent) {
        match event {
            state::AppEvent::Snapshot(snapshot) => self.0.on_snapshot(snapshot),
            state::AppEvent::Delta(delta) => self.0.on_delta(delta),
        }
    }
}

/// One cross-platform application controller.
#[derive(uniffi::Object)]
pub struct MobileAppController {
    controller: AppController,
    runtime: RuntimeHost,
}

#[uniffi::export]
impl MobileAppController {
    /// Open Core and drive it through one controller.
    ///
    /// `configPath` is selected by the app inside its persistent sandbox. A
    /// diagnostic context reserves the Core trace before configuration loads,
    /// so startup failures stay observable. Platform trust is supplied as data
    /// where Rust cannot enumerate the platform certificate store. Both are
    /// optional; the bundle is read once and there is no process-global state.
    #[uniffi::constructor]
    pub fn open(
        config_path: String,
        secret_store: Arc<dyn SecretStore>,
        diagnostic_context: Option<Arc<DiagnosticContext>>,
        platform_trust: Option<Vec<u8>>,
        attachment_cache_dir: Option<String>,
    ) -> Result<Arc<Self>, FfiError> {
        if config_path.is_empty() || config_path.len() > MAX_PATH_BYTES {
            return Err(FfiError::invalid_input());
        }
        let attachment_cache_dir = match attachment_cache_dir {
            Some(dir) => {
                if dir.is_empty() || dir.len() > MAX_PATH_BYTES {
                    return Err(FfiError::invalid_input());
                }
                Some(std::path::PathBuf::from(dir))
            }
            None => None,
        };
        let platform_trust = platform_trust.map(platform_trust_pem).transpose()?;
        let secrets: Arc<dyn CoreSecretStore> = Arc::new(SecretStoreAdapter::new(secret_store));
        let core_context = match diagnostic_context {
            Some(context) => Some(context.take_core().ok_or_else(FfiError::conflict)?),
            None => None,
        };
        let runtime = RuntimeHost::start()?;
        let path = Path::new(&config_path);
        let core = match core_context {
            Some(context) => Core::open_with_diagnostics_and_platform_roots(
                path,
                secrets,
                context,
                platform_trust,
            ),
            None => Core::open_with_platform_roots(path, secrets, platform_trust),
        }
        .map(|core| core.configure_attachment_cache_dir(attachment_cache_dir))
        .map_err(|error| FfiError::from(crate::app_state::AppError::from(error)))?;
        Ok(Arc::new(Self {
            controller: AppController::new(state::live_backend(Arc::new(core))),
            runtime,
        }))
    }

    /// Open Core with a process-local secret store.
    ///
    /// Intended for Simulator and platform tests: secrets are lost on exit and
    /// are never written to disk. Production uses [`Self::open`] with the
    /// Keychain or Keystore store.
    #[uniffi::constructor]
    pub fn open_with_memory_secret_store(config_path: String) -> Result<Arc<Self>, FfiError> {
        Self::open(config_path, MemorySecretStore::new(), None, None, None)
    }

    /// Build a controller over one deterministic scenario.
    ///
    /// No profile, network or secret store is opened; this is the Debug,
    /// preview and agent path on both platforms.
    #[uniffi::constructor]
    pub fn scenario(scenario_id: String) -> Result<Arc<Self>, FfiError> {
        let runtime = RuntimeHost::start()?;
        let controller = AppController::for_scenario(&scenario_id).map_err(FfiError::from)?;
        Ok(Arc::new(Self {
            controller,
            runtime,
        }))
    }

    /// Build a Debug scenario controller with a real attachment cache directory.
    ///
    /// The fixture scenario writes deterministic image bytes, so the platform UI
    /// test can exercise the production ensure -> hydrate -> render path. The
    /// directory is purgeable shell storage supplied by the caller.
    #[uniffi::constructor]
    pub fn scenario_with_attachment_cache(
        scenario_id: String,
        attachment_cache_dir: Option<String>,
    ) -> Result<Arc<Self>, FfiError> {
        let runtime = RuntimeHost::start()?;
        let controller = AppController::for_scenario_with_attachment_cache(
            &scenario_id,
            attachment_cache_dir.map(std::path::PathBuf::from),
        )
        .map_err(FfiError::from)?;
        Ok(Arc::new(Self {
            controller,
            runtime,
        }))
    }

    /// Build a controller from a JSON-described fixture. The data comes from
    /// the platform fixture catalog; the backend and policy are the same as
    /// production scenarios.
    #[uniffi::constructor]
    pub fn fixture(json: String) -> Result<Arc<Self>, FfiError> {
        let runtime = RuntimeHost::start()?;
        let controller = AppController::for_fixture(&json).map_err(FfiError::from)?;
        Ok(Arc::new(Self {
            controller,
            runtime,
        }))
    }

    /// Immutable snapshot of one store scope.
    pub fn snapshot(&self, scope: StoreScope) -> StoreSnapshot {
        self.controller.snapshot(scope)
    }

    /// Execute one user intent and wait for its state transition.
    pub fn dispatch(&self, action: AppAction) -> Result<(), FfiError> {
        let controller = &self.controller;
        match self.runtime.handle().block_on(async {
            tokio::time::timeout(DISPATCH_TIMEOUT, controller.dispatch(action)).await
        }) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(FfiError::from(error)),
            Err(_) => Err(FfiError::timeout()),
        }
    }

    /// Report what one invitation would do before any pairing attempt starts.
    ///
    /// A shell calls this from the camera/paste flow. The result carries the
    /// canonical origin, the plaintext/local-network facts and any conflict
    /// with the origin this instance is bound to. Nothing is persisted and no
    /// network call happens.
    pub fn pairing_preflight(
        &self,
        uri: String,
    ) -> Result<crate::api::InvitationPreflight, FfiError> {
        if uri.is_empty() || uri.len() > MAX_INVITATION_BYTES {
            return Err(FfiError::invalid_input());
        }
        let controller = &self.controller;
        match self.runtime.handle().block_on(async {
            tokio::time::timeout(DISPATCH_TIMEOUT, controller.pairing_preflight(&uri)).await
        }) {
            Ok(Ok(preflight)) => Ok(preflight),
            Ok(Err(error)) => Err(FfiError::from(error)),
            Err(_) => Err(FfiError::timeout()),
        }
    }

    /// Execute one user intent for a specific open conversation.
    ///
    /// The Core controller validates that `session` is still the open
    /// conversation at the `generation` the caller observed, so a switch or a
    /// reopen of the same session between the platform tap and this call
    /// returns `NotOpen` instead of retargeting the action.
    pub fn dispatch_scoped(
        &self,
        session: state::SessionRef,
        generation: u64,
        action: AppAction,
    ) -> Result<(), FfiError> {
        let controller = &self.controller;
        match self.runtime.handle().block_on(async {
            tokio::time::timeout(
                DISPATCH_TIMEOUT,
                controller.dispatch_scoped(&session, generation, action),
            )
            .await
        }) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(FfiError::from(error)),
            Err(_) => Err(FfiError::timeout()),
        }
    }

    /// Read one persisted draft without projecting it into the open
    /// conversation.
    ///
    /// Auxiliary draft slots (for example a pending-send record) use this; the
    /// normal composer flow uses the `LoadDraft` action and the snapshot field.
    pub fn read_draft(
        &self,
        host_id: String,
        session_id: String,
    ) -> Result<Option<String>, FfiError> {
        if host_id.is_empty() || session_id.is_empty() {
            return Err(FfiError::invalid_input());
        }
        let controller = &self.controller;
        let session = state::SessionRef::new(host_id, session_id);
        match self.runtime.handle().block_on(async {
            tokio::time::timeout(DRAFT_TIMEOUT, controller.read_draft(&session)).await
        }) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(FfiError::from(error)),
            Err(_) => Err(FfiError::timeout()),
        }
    }

    /// Register an observer and return its subscription identity.
    pub fn subscribe(&self, observer: Arc<dyn AppStateObserver>) -> u64 {
        self.controller
            .subscribe(Arc::new(ObserverBridge(observer)))
            .id
    }

    /// Remove one observer.
    pub fn unsubscribe(&self, subscription: u64) -> bool {
        self.controller
            .unsubscribe(state::SubscriptionHandle { id: subscription })
    }

    /// Scenario identity for scenario controllers.
    pub fn scenario_id(&self) -> Option<String> {
        self.controller.scenario_id().map(str::to_owned)
    }

    /// Stop the active observation.
    pub fn shutdown(&self) {
        let _guard = self.runtime.handle().enter();
        self.controller.shutdown();
    }
}

impl Drop for MobileAppController {
    fn drop(&mut self) {
        // Abort background observation, host-monitor, pairing and wait tasks
        // before `RuntimeHost::drop` tears down the Tokio runtime.
        self.controller.shutdown();
    }
}

#[cfg(test)]
mod fixture_delta_tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Collect(Mutex<Vec<state::LiveDelta>>);

    impl AppStateObserver for Collect {
        fn on_snapshot(&self, _snapshot: StoreSnapshot) {}
        fn on_delta(&self, delta: LiveDelta) {
            self.0.lock().expect("deltas").push(delta);
        }
    }

    #[test]
    fn fixture_send_emits_preview_delta_through_uniffi_controller() {
        let json = r#"{
          "host_id":"studio-mac","active_session":"s-001",
          "sessions":[{"session_id":"s-001","title":"t","cwd":"/w","created_at_unix_ms":1,
            "updated_at_unix_ms":2,"running":false,"agent_available":true,"blank":false,
            "parent_session_id":"","origin":"native","history_cursor":"",
            "source_capabilities":null,"queued_prompts":0,"archived":false,"instance_id":""}],
          "conversation":[{"id":"m1","role":"user","text":"hello","at":10}],
          "stream_text":"Streaming fixture reply","reply_text":"Completed fixture reply"
        }"#;
        let controller = MobileAppController::fixture(json.to_owned()).unwrap();
        let collect = Arc::new(Collect::default());
        controller.subscribe(collect.clone());
        controller
            .dispatch(AppAction::OpenConversation {
                session: state::SessionRef::new("studio-mac", "s-001"),
            })
            .unwrap();
        controller
            .dispatch(AppAction::SendMessage {
                text: "Fixture prompt".to_owned(),
                delivery: state::AppDeliveryChoice::Queue,
            })
            .unwrap();
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(30));
            if collect
                .0
                .lock()
                .expect("deltas")
                .iter()
                .any(|delta| matches!(delta, LiveDelta::TextDelta { .. }))
            {
                return;
            }
        }
        panic!("no text delta through MobileAppController");
    }
}

#[cfg(test)]
mod scenario_approval_tests {
    use super::*;

    #[test]
    fn idle_ready_snapshot_has_a_pending_approval() {
        let scenario = state::scenario_by_id("conversation.idle-ready").unwrap();
        assert_eq!(
            scenario.approvals.len(),
            1,
            "scenario seed lost its approval"
        );
        let controller =
            MobileAppController::scenario("conversation.idle-ready".to_owned()).unwrap();
        controller
            .dispatch(AppAction::OpenConversation {
                session: state::SessionRef::new("host-local", "session-idle"),
            })
            .unwrap();
        let mut snapshot = controller.snapshot(StoreScope::All);
        for _ in 0..200 {
            let StoreSnapshot::All(ref all) = snapshot else {
                break;
            };
            if !all.conversation.approvals.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            snapshot = controller.snapshot(StoreScope::All);
        }
        let StoreSnapshot::All(all) = snapshot else {
            panic!("expected all-store snapshot");
        };
        let approvals = &all.conversation.approvals;
        assert!(
            !approvals.is_empty(),
            "no approvals in snapshot: {approvals:?}"
        );
        assert_eq!(approvals[0].state, "APPROVAL_STATE_PENDING");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder {
        snapshots: Mutex<usize>,
        deltas: Mutex<usize>,
    }

    impl AppStateObserver for Recorder {
        fn on_snapshot(&self, _snapshot: StoreSnapshot) {
            *self.snapshots.lock().expect("snapshots") += 1;
        }

        fn on_delta(&self, _delta: LiveDelta) {
            *self.deltas.lock().expect("deltas") += 1;
        }
    }

    #[test]
    fn scenario_controller_projects_every_store() {
        let controller = MobileAppController::scenario("conversation.idle-ready".to_owned())
            .expect("controller");
        assert_eq!(
            controller.scenario_id().as_deref(),
            Some("conversation.idle-ready")
        );
        match controller.snapshot(StoreScope::All) {
            StoreSnapshot::All(all) => {
                assert_eq!(all.conversation.timeline.len(), 2);
                assert_eq!(all.conversation.approvals.len(), 1);
                assert_eq!(all.session_list.rows.len(), 2);
                assert!(all.session_management.catalog.is_some());
            }
            other => panic!("unexpected snapshot {other:?}"),
        }
        controller.shutdown();
    }

    #[test]
    fn dispatching_and_observing_cross_the_boundary() {
        let controller = MobileAppController::scenario("conversation.idle-ready".to_owned())
            .expect("controller");
        let recorder = Arc::new(Recorder::default());
        let subscription = controller.subscribe(recorder.clone());
        controller
            .dispatch(AppAction::OpenConversation {
                session: state::SessionRef::new("host-local", "session-idle"),
            })
            .expect("open");
        controller
            .dispatch(AppAction::SendMessage {
                text: "hello".to_owned(),
                delivery: state::AppDeliveryChoice::Queue,
            })
            .expect("send");
        assert!(*recorder.snapshots.lock().expect("snapshots") > 0);
        assert!(controller.unsubscribe(subscription));
        assert!(!controller.unsubscribe(subscription));
    }

    #[test]
    fn failures_carry_the_projection_error_code() {
        let controller = MobileAppController::scenario("sessions.multi-workspace".to_owned())
            .expect("controller");
        let error = controller
            .dispatch(AppAction::SendMessage {
                text: "hello".to_owned(),
                delivery: state::AppDeliveryChoice::Queue,
            })
            .expect_err("no conversation");
        assert_eq!(error.app_error().code, crate::app_state::ErrorCode::NotOpen);

        let error = MobileAppController::scenario("missing".to_owned())
            .err()
            .expect("scenario");
        assert_eq!(
            error.app_error().code,
            crate::app_state::ErrorCode::UnknownScenario
        );
    }

    fn fixture_controller(extra: &str) -> Arc<MobileAppController> {
        let json = format!(
            r#"{{
          "host_id":"studio-mac","active_session":"s-001",
          "sessions":[{{"session_id":"s-001","title":"t","cwd":"/w","created_at_unix_ms":1,
            "updated_at_unix_ms":2,"running":false,"agent_available":true,"blank":false,
            "parent_session_id":"","origin":"native","history_cursor":"",
            "source_capabilities":null,"queued_prompts":0,"archived":false,"instance_id":""}}]{extra}
        }}"#
        );
        MobileAppController::fixture(json).expect("fixture controller")
    }

    fn management(controller: &MobileAppController) -> state::SessionManagementSnapshot {
        match controller.snapshot(StoreScope::SessionManagement) {
            StoreSnapshot::SessionManagement(snapshot) => snapshot,
            other => panic!("unexpected snapshot {other:?}"),
        }
    }

    #[test]
    fn fixture_session_management_actions_project_details_agents_and_support() {
        let controller = fixture_controller("");
        let session = state::SessionRef::new("studio-mac", "s-001");
        controller
            .dispatch(AppAction::LoadSessionDetails { session })
            .expect("details");
        let snapshot = management(&controller);
        assert_eq!(snapshot.details_status, state::LoadStatus::Ready);
        assert_eq!(snapshot.details.expect("details").session_id, "s-001");

        controller
            .dispatch(AppAction::LoadSessionAgents {
                host_id: "studio-mac".to_owned(),
            })
            .expect("agents");
        let snapshot = management(&controller);
        assert_eq!(snapshot.agents_status, state::LoadStatus::Ready);
        assert_eq!(snapshot.agents[0].agent_id, "agent-1");

        controller
            .dispatch(AppAction::LoadSessionCreateSupport {
                host_id: "studio-mac".to_owned(),
            })
            .expect("support");
        assert!(management(&controller).can_create);
    }

    #[test]
    fn fixture_attachment_and_operation_actions_project_their_snapshots() {
        let controller = fixture_controller(
            r#","attachment_descriptors":[{"attachment_ref":"att-1","name":"a.png","media_type":"image/png","size":3}],
            "retained_operations":[{"operation_id":"send-1","kind":"send","host_id":"studio-mac","session_id":"s-001","status":"uncertain"}],
            "pending_operations":[{"operation_id":"cmd-1","kind":"control","host_id":"studio-mac"}]"#,
        );
        controller
            .dispatch(AppAction::DescribeAttachment {
                session: state::SessionRef::new("studio-mac", "s-001"),
                attachment_ref: "att-1".to_owned(),
            })
            .expect("describe");
        let attachments = match controller.snapshot(StoreScope::Attachments) {
            StoreSnapshot::Attachments(snapshot) => snapshot,
            other => panic!("unexpected snapshot {other:?}"),
        };
        assert_eq!(attachments.descriptors.len(), 1);
        assert_eq!(attachments.descriptors[0].name, "a.png");

        controller
            .dispatch(AppAction::LoadRetainedOperations)
            .expect("operations");
        let shell = match controller.snapshot(StoreScope::Shell) {
            StoreSnapshot::Shell(snapshot) => snapshot,
            other => panic!("unexpected snapshot {other:?}"),
        };
        assert_eq!(shell.retained_operations.len(), 1);
        assert_eq!(shell.pending_operations.len(), 1);

        controller
            .dispatch(AppAction::RecoverPendingCommand {
                operation_id: "cmd-1".to_owned(),
            })
            .expect("recover");
        let shell = match controller.snapshot(StoreScope::Shell) {
            StoreSnapshot::Shell(snapshot) => snapshot,
            other => panic!("unexpected snapshot {other:?}"),
        };
        assert_eq!(shell.pending_operations[0].status, "confirmed");
    }

    #[test]
    fn cloud_domain_crosses_the_binding_through_the_shell_snapshot() {
        let controller = MobileAppController::scenario("conversation.idle-ready".to_owned())
            .expect("controller");
        controller
            .dispatch(AppAction::CloudDirectory)
            .expect("directory");
        let shell = match controller.snapshot(StoreScope::Shell) {
            StoreSnapshot::Shell(shell) => shell,
            other => panic!("unexpected snapshot {other:?}"),
        };
        assert!(shell.cloud.account.is_some());
        assert_eq!(shell.cloud.directory[0].host_id, "host-local");
        assert!(shell.cloud.error.is_none());
    }

    #[test]
    fn platform_trust_input_is_bounded_and_nonempty() {
        assert!(platform_trust_pem(Vec::new()).is_err());
        assert!(platform_trust_pem(vec![b'x'; MAX_CA_PEM_BYTES + 1]).is_err());
        let pem = b"-----BEGIN CERTIFICATE-----\n-----END CERTIFICATE-----\n".to_vec();
        assert_eq!(platform_trust_pem(pem.clone()).unwrap(), pem);
    }

    #[test]
    fn drop_shuts_down_active_observation_cleanly() {
        let controller = MobileAppController::scenario("conversation.idle-ready".to_owned())
            .expect("controller");
        controller
            .dispatch(AppAction::OpenConversation {
                session: state::SessionRef::new("host-local", "session-idle"),
            })
            .expect("open conversation");
        // Drop without calling `shutdown()` explicitly: `MobileAppController::drop`
        // must abort background tasks before `RuntimeHost::drop` joins.
        drop(controller);
    }

    #[test]
    fn shutdown_enters_runtime_and_stops_host_monitor() {
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::atomic::{AtomicBool, Ordering};
        type BF<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
        struct MonitorStopBackend {
            inner: state::ScenarioBackend,
            stopped: Arc<AtomicBool>,
        }
        impl state::CoreBackend for MonitorStopBackend {
            fn load_shell(&self) -> BF<'_, crate::api::CoreResult<state::ShellStatus>> {
                self.inner.load_shell()
            }
            fn connect_host(
                &self,
                host_id: &str,
            ) -> BF<'_, crate::api::CoreResult<crate::api::ConnectionSnapshot>> {
                self.inner.connect_host(host_id)
            }
            fn disconnect_host(&self, host_id: &str) {
                self.inner.disconnect_host(host_id)
            }
            fn load_session_page(
                &self,
                request: &crate::api::SessionListRequest,
            ) -> BF<'_, crate::api::CoreResult<crate::api::SessionList>> {
                state::CoreBackend::load_session_page(&self.inner, request)
            }
            fn load_session_capabilities(
                &self,
                key: &crate::api::SessionKey,
            ) -> BF<'_, crate::api::CoreResult<Option<crate::api::SessionCapabilities>>>
            {
                self.inner.load_session_capabilities(key)
            }
            fn load_model_catalog(
                &self,
                key: &crate::api::SessionKey,
            ) -> BF<'_, crate::api::CoreResult<crate::api::ModelCatalog>> {
                self.inner.load_model_catalog(key)
            }
            fn read_session_model(
                &self,
                key: &crate::api::SessionKey,
            ) -> BF<'_, crate::api::CoreResult<crate::api::SessionModel>> {
                self.inner.read_session_model(key)
            }
            fn select_session_model(
                &self,
                key: &crate::api::SessionKey,
                provider: &str,
                model: &str,
                effort: Option<&str>,
            ) -> BF<'_, crate::api::CoreResult<crate::api::CommandHandle>> {
                self.inner
                    .select_session_model(key, provider, model, effort)
            }
            fn create_session(
                &self,
                host_id: &str,
                input: crate::api::CreateSessionInput,
                instance_id: Option<&str>,
            ) -> BF<'_, crate::api::CoreResult<crate::api::CommandHandle>> {
                self.inner.create_session(host_id, input, instance_id)
            }
            fn fork_session(
                &self,
                key: &crate::api::SessionKey,
            ) -> BF<'_, crate::api::CoreResult<crate::api::ForkOutcome>> {
                self.inner.fork_session(key)
            }
            fn load_history(
                &self,
                key: &crate::api::SessionKey,
                continuation: Option<String>,
            ) -> BF<'_, crate::api::CoreResult<crate::history::HistoryPage>> {
                self.inner.load_history(key, continuation)
            }
            fn send_message(
                &self,
                key: &crate::api::SessionKey,
                text: &str,
                delivery: crate::api::DeliveryMode,
            ) -> BF<'_, crate::api::CoreResult<crate::api::CommandHandle>> {
                self.inner.send_message(key, text, delivery)
            }
            fn load_queue(
                &self,
                key: &crate::api::SessionKey,
            ) -> BF<'_, crate::api::CoreResult<crate::api::PendingQueue>> {
                self.inner.load_queue(key)
            }
            fn mutate_queue(
                &self,
                key: &crate::api::SessionKey,
                item_id: &str,
                action: crate::api::PendingQueueAction,
                text: &str,
            ) -> BF<'_, crate::api::CoreResult<crate::api::CommandHandle>> {
                self.inner.mutate_queue(key, item_id, action, text)
            }
            fn interrupt(
                &self,
                key: &crate::api::SessionKey,
            ) -> BF<'_, crate::api::CoreResult<crate::api::CommandHandle>> {
                self.inner.interrupt(key)
            }
            fn wait_for_quiescence(
                &self,
                key: &crate::api::SessionKey,
                timeout_ms: u64,
            ) -> BF<'_, crate::api::CoreResult<crate::api::WaitObservation>> {
                self.inner.wait_for_quiescence(key, timeout_ms)
            }
            fn resolve_approval(
                &self,
                host_id: &str,
                approval_id: &str,
                approve: bool,
                digest: &[u8],
                version: i64,
            ) -> BF<'_, crate::api::CoreResult<crate::api::CommandHandle>> {
                self.inner
                    .resolve_approval(host_id, approval_id, approve, digest, version)
            }
            fn answer_questions(
                &self,
                key: &crate::api::SessionKey,
                batch: &crate::api::QuestionBatchInfo,
                answers: Vec<crate::api::QuestionAnswer>,
            ) -> BF<'_, crate::api::CoreResult<crate::api::CommandHandle>> {
                self.inner.answer_questions(key, batch, answers)
            }
            fn observe(
                &self,
                key: &crate::api::SessionKey,
                interests: crate::api::ObservationInterests,
            ) -> BF<'_, crate::api::CoreResult<state::SessionSubscription>> {
                self.inner.observe(key, interests)
            }
            fn load_diagnostics(
                &self,
            ) -> BF<'_, crate::api::CoreResult<crate::api::DiagnosticsSnapshot>> {
                self.inner.load_diagnostics()
            }
            fn export_diagnostics(
                &self,
                path: &str,
            ) -> BF<'_, crate::api::CoreResult<crate::api::ExportManifest>> {
                self.inner.export_diagnostics(path)
            }
            fn download_attachment(
                &self,
                request: state::AttachmentRequest,
                progress: tokio::sync::mpsc::UnboundedSender<crate::api::DownloadProgress>,
                cancellation: crate::api::Cancellation,
            ) -> BF<'_, crate::api::CoreResult<crate::api::DownloadOutcome>> {
                self.inner
                    .download_attachment(request, progress, cancellation)
            }
            fn stop_host_monitor(&self) -> BF<'_, crate::api::CoreResult<()>> {
                let stopped = Arc::clone(&self.stopped);
                Box::pin(async move {
                    stopped.store(true, Ordering::SeqCst);
                    Ok(())
                })
            }
        }

        let scenario = state::scenario_by_id("conversation.idle-ready").expect("scenario");
        let stopped = Arc::new(AtomicBool::new(false));
        let backend = Arc::new(MonitorStopBackend {
            inner: state::ScenarioBackend::new(scenario),
            stopped: Arc::clone(&stopped),
        });
        let controller = MobileAppController {
            controller: AppController::new(backend),
            runtime: RuntimeHost::start().expect("runtime"),
        };
        controller.shutdown();
        for _ in 0..50 {
            if stopped.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            stopped.load(Ordering::SeqCst),
            "MobileAppController::shutdown did not enter the runtime to stop host monitor"
        );
    }
}

#[cfg(test)]
mod preflight_tests {
    use super::*;
    use crate::ErrorCode;

    #[test]
    fn pairing_preflight_through_uniffi_reports_flags_without_starting_pairing() {
        let controller =
            MobileAppController::scenario("conversation.idle-ready".to_owned()).unwrap();
        let uri =
            "whalerein://pair?v=1&access=http%3A%2F%2F192.168.1.20%3A8080&host=host-1&token=t";
        let preflight = controller
            .pairing_preflight(uri.to_owned())
            .expect("preflight");
        assert_eq!(preflight.access_origin, "http://192.168.1.20:8080/");
        assert_eq!(preflight.host_id, "host-1");
        assert!(preflight.is_insecure_http);
        assert!(preflight.is_local_network);
        assert!(preflight.conflicts_with_bound_origin.is_none());
        // The preflight never starts an attempt: the shell stays unarmed.
        let StoreSnapshot::Shell(shell) = controller.snapshot(StoreScope::Shell) else {
            panic!("expected shell snapshot");
        };
        assert!(!shell.pairing.loading);
        assert!(shell.pairing.prompt.is_none());

        assert!(controller.pairing_preflight(String::new()).is_err());
        let error = controller
            .pairing_preflight("not a link".to_owned())
            .expect_err("malformed invitation");
        assert_eq!(error.app_error().code, ErrorCode::InvitationInvalid);
    }
}
