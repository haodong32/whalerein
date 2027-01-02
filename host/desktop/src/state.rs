//! Process-local Hub state owned by the tray.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager};
use whalerein_hub::cloud::{CloudError, EnrollmentRejection};
use whalerein_hub::runtime::RuntimeSnapshot;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::router::{HostRouter, PairingCompletionHook};
use whalerein_hub::{AuthorityId, CatalogInstance, Hub, HubConfig, ServiceMode};

use crate::auth::{self, Account, AccountClient, SignInState, SignInView};
use crate::runtime::{Runtime, ServiceSelection};
use crate::service::{
    self, CloudEnvironment, Mode, ServiceConfig, ServiceRuntime, StandaloneServerConfig,
};
use crate::sleep_guard::SleepGuard;

/// One source the tray has discovered, cached so the UI can attach it later.
pub struct Discovered {
    pub source: whalerein_hub::DiscoveredSource,
}

/// Terminal outcome of a Standalone pairing this Host admitted because the
/// matching invitation was still displayed in the Pairing window.
///
/// The Host router reports it through its completion hook, so the window can
/// show the paired device without polling the owner snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PairedOutcome {
    /// Device-reported display name used for the window detail.
    pub(crate) display_name: String,
}

/// Active Standalone pairing state shown by the tray UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingPairing {
    pub(crate) expires_at_unix_ms: i64,
    /// Set once the Host auto-approves a claim for this invitation.
    /// `pairing_status` reports it as the terminal `paired` state until a new
    /// invitation or a close clears the attempt.
    pub(crate) paired: Option<PairedOutcome>,
}

/// The service selection a Standalone pairing invitation is scoped to.
///
/// A mode switch or relay edit advances the pairing epoch before it finishes
/// reconfiguring the runtime and updating the service selection. A mint that
/// starts inside that window clears to a newer epoch, so the epoch alone cannot
/// reject it. `begin_pairing` captures this selection before minting and
/// `install_pending_pairing` revalidates it under the service-operation guard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PairingSelection {
    mode: Mode,
    server: Option<StandaloneServerKey>,
}

/// The identity-relevant part of one Standalone profile.
///
/// The relay credential is deliberately excluded: two selections differ when the
/// server, endpoint or Host id changes, and a comparison must never copy a bearer
/// secret around.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StandaloneServerKey {
    access_origin: String,
    ws_url: String,
    host_id: String,
}

impl StandaloneServerKey {
    fn of(server: &StandaloneServerConfig) -> Self {
        Self {
            access_origin: server.access_origin.clone(),
            ws_url: server.ws_url.clone(),
            host_id: server.host_id.clone(),
        }
    }
}

/// Shared tray state. The Hub is absent only when startup failed; the error is
/// kept so the UI can explain the failure instead of crashing.
pub struct AppState {
    runtime: Mutex<Option<Arc<Runtime>>>,
    startup_error: Mutex<Option<String>>,
    pub(crate) discovery: Mutex<Vec<Discovered>>,
    pub(crate) pending_pairing: Mutex<Option<PendingPairing>>,
    pairing_epoch: AtomicU64,
    /// Test-only observation of the invitation binding handed to the Host
    /// router. The router owns the real token and hook; this mirror only lets
    /// unit tests assert which claim `token_hash` a mint registered and that a
    /// close cleared it.
    #[cfg(test)]
    pub(crate) registered_pairing_token: Mutex<Option<String>>,
    service: Mutex<ServiceRuntime>,
    service_ops: tokio::sync::Mutex<()>,
    cloud_wake: tokio::sync::Notify,
    sign_in: Mutex<SignInAttempt>,
    products: crate::products::ProductRegistry,
    /// Holds the OS idle-sleep assertion while the keep-awake contract is met.
    sleep_guard: Arc<SleepGuard>,
    #[cfg(test)]
    disconnect_persisted: tokio::sync::Notify,
    /// Test-only gate that parks a disconnect after the cleared selection is
    /// persisted, so concurrent tray actions can be exercised deterministically
    /// without relying on a slow relay handshake.
    #[cfg(test)]
    disconnect_gate: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct SignInAttempt {
    generation: u64,
    view: SignInView,
    cancel: Option<tokio::task::AbortHandle>,
}

#[derive(Clone)]
struct Selection {
    data_dir: std::path::PathBuf,
    installation_id: String,
    config: ServiceConfig,
}

impl Selection {
    fn client(&self) -> AccountClient {
        AccountClient::new(self.config.environment, &self.installation_id)
    }
}

fn cloud_account_is_current(current: Option<&Account>, expected: &Account) -> bool {
    current.is_some_and(|current| {
        current.workspace() == expected.workspace()
            && current.email() == expected.email()
            && current.bearer() == expected.bearer()
    })
}

impl AppState {
    pub fn new() -> Self {
        Self::with_sleep_guard(Arc::new(SleepGuard::platform()))
    }

    /// Compose the process state around an already-built sleep guard.
    fn with_sleep_guard(sleep_guard: Arc<SleepGuard>) -> Self {
        Self {
            runtime: Mutex::new(None),
            startup_error: Mutex::new(None),
            discovery: Mutex::new(Vec::new()),
            pending_pairing: Mutex::new(None),
            pairing_epoch: AtomicU64::new(0),
            #[cfg(test)]
            registered_pairing_token: Mutex::new(None),
            service: Mutex::new(ServiceRuntime::default()),
            service_ops: tokio::sync::Mutex::new(()),
            cloud_wake: tokio::sync::Notify::new(),
            sign_in: Mutex::new(SignInAttempt::default()),
            products: crate::products::ProductRegistry::new(),
            sleep_guard,
            #[cfg(test)]
            disconnect_persisted: tokio::sync::Notify::new(),
            #[cfg(test)]
            disconnect_gate: tokio::sync::Mutex::new(()),
        }
    }

    #[cfg(test)]
    pub(crate) async fn wait_disconnect_persisted(&self) {
        self.disconnect_persisted.notified().await;
    }

    /// Park the next disconnect after its cleared selection is persisted.
    ///
    /// Holding this guard recreates the in-flight disconnect window without a
    /// slow relay: the disconnect keeps the service-op lock while the test
    /// toggles tray settings and observes the persisted/memory split.
    #[cfg(test)]
    pub(crate) async fn hold_disconnect(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.disconnect_gate.lock().await
    }

    /// The running runtime, or the startup failure that prevented one.
    pub(crate) fn runtime(&self) -> Result<Arc<Runtime>, String> {
        self.runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or_else(|| {
                self.startup_error
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
                    .unwrap_or_else(|| "the Hub service is not available".to_string())
            })
    }

    pub(crate) fn set_runtime(&self, runtime: Arc<Runtime>) {
        *self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(runtime);
    }

    /// Record the state directory as soon as startup resolves it, before the
    /// Hub store is opened. Startup-failure diagnostics (the logs folder) then
    /// still resolve paths under the same data directory without a runtime.
    pub(crate) fn set_data_dir(&self, data_dir: &std::path::Path) {
        self.service().data_dir = data_dir.to_path_buf();
    }

    /// Resolve the Hub logs folder from the recorded state directory without
    /// requiring a live runtime. Returns `None` when startup could not even
    /// resolve the state directory.
    pub(crate) fn logs_dir(&self) -> Option<std::path::PathBuf> {
        let data_dir = self.service().data_dir.clone();
        (!data_dir.as_os_str().is_empty()).then(|| data_dir.join("host").join("logs"))
    }

    pub fn hub(&self) -> Result<Arc<Hub>, String> {
        self.runtime().map(|runtime| runtime.hub())
    }

    pub fn identity(&self) -> Option<Arc<HostIdentity>> {
        self.runtime().ok().map(|runtime| runtime.identity())
    }

    /// Canonical runtime status. Every UI status command projects this value.
    pub fn runtime_snapshot(&self) -> Result<RuntimeSnapshot, String> {
        self.runtime().map(|runtime| runtime.snapshot())
    }

    /// Loopback diagnostics address for the Advanced section only.
    pub fn diagnostics_endpoint(&self) -> Result<Option<String>, String> {
        self.runtime().map(|runtime| runtime.diagnostics_endpoint())
    }

    pub fn wake_supervisor(&self) {
        if let Ok(runtime) = self.runtime() {
            runtime.wake_supervisor();
        }
    }

    pub(crate) fn products(&self) -> &crate::products::ProductRegistry {
        &self.products
    }

    /// Record why the Hub is absent and publish the same reason through
    /// `ServiceSettings.error`, so Settings and Advanced explain the startup
    /// failure instead of rendering an empty, apparently usable Hub.
    pub fn set_startup_error(&self, error: impl Into<String>) {
        let error = error.into();
        *self
            .startup_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error.clone());
        let mut service = self.service();
        // A startup failure is durable configuration/state damage, never a
        // transient Cloud operation error that a later sync may clear.
        service.config_error = Some(error);
        service.error = None;
    }

    fn service(&self) -> std::sync::MutexGuard<'_, ServiceRuntime> {
        self.service
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn sign_in(&self) -> std::sync::MutexGuard<'_, SignInAttempt> {
        self.sign_in
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn is_standalone_mode(&self) -> bool {
        self.service_settings().mode == "standalone"
            && self
                .hub()
                .ok()
                .is_some_and(|hub| hub.service_status().mode == Some(ServiceMode::Standalone))
    }

    pub fn service_settings(&self) -> service::ServiceSettings {
        let mut settings = self.service().settings();
        // A relay composition failure lives on the Runtime (`startup_error`)
        // until a successful reconfigure/rebind clears it. Project it so a
        // preference/rename save that only repairs `service.json` cannot hide
        // that the relay is still uncomposed. Durable config-file damage keeps
        // precedence; otherwise the startup failure stays visible over a
        // transient Cloud/relay error.
        if let Ok(runtime) = self.runtime() {
            if let Some(startup_error) = runtime.startup_error() {
                let config_error = self.service().config_error.clone();
                settings.error = Some(config_error.unwrap_or(startup_error));
            }
        }
        settings
    }

    /// Persist the keep-awake-while-sharing preference and apply it immediately.
    ///
    /// The toggle is explicit opt-in. A failed save leaves both memory and the
    /// OS state untouched, and the returned value is the effective setting.
    ///
    /// Serialized with every other selection mutation (mode switch, enrollment,
    /// disconnect, sign-out): the persisted profile is a read-modify-write, and
    /// those operations save their change before awaiting transport shutdown.
    /// Saving this preference outside the same guard could overwrite the newer
    /// profile with the stale pre-await snapshot.
    pub async fn set_prevent_sleep(&self, enabled: bool) -> Result<bool, String> {
        let _guard = self.service_ops.lock().await;
        let mut selection = self.selection()?;
        selection.config.prevent_sleep = enabled;
        service::save_config(&selection.data_dir, &selection.config)?;
        {
            let mut service = self.service();
            service.configured = selection.config;
            // The selection is now a valid persisted file: a config-load error
            // is repaired. A runtime relay-composition error stays on the
            // Runtime until a successful reconfigure, and transient operation
            // errors keep their own lifecycle.
            service.config_error = None;
        }
        self.sync_sleep_guard();
        Ok(self.service_settings().prevent_sleep)
    }

    /// Recompute the keep-awake contract and apply it to the sleep guard.
    ///
    /// The contract is `prevent_sleep` AND a configured service (Cloud signed
    /// in, or a Standalone server enrolled) AND at least one shared Agent.
    /// Sharing is read synchronously from the Hub's checked catalog instead of
    /// the asynchronous `source_views` discovery: `source_views` reports the
    /// same checked flag for registered Agents and always reports
    /// `remote_enabled == false` for unregistered candidates, so the tray's
    /// short tick does not need a second discovery round-trip.
    ///
    /// Returns whether an OS assertion is now held. Every caller can rely on a
    /// false contract releasing the assertion, including a missing runtime.
    pub(crate) fn sync_sleep_guard(&self) -> bool {
        let catalog = self.hub().ok().and_then(|hub| hub.owner_catalog().ok());
        self.sync_sleep_guard_with_catalog(catalog.as_deref().unwrap_or(&[]))
    }

    /// Apply the keep-awake contract using an owner catalog already projected
    /// for this tick. Keeps the sharing decision identical to
    /// [`Self::sync_sleep_guard`] without projecting the catalog a second time.
    pub(crate) fn sync_sleep_guard_with_catalog(&self, catalog: &[CatalogInstance]) -> bool {
        let (enabled, service_ready) = {
            let service = self.service();
            let ready = match service.configured.mode {
                Mode::Cloud => service.account.is_some(),
                // The persisted self-hosted profile is the enrollment; the
                // Cloud-only `enrolled` flag never tracks Standalone.
                Mode::Standalone => service.configured.standalone().is_some(),
            };
            (service.configured.prevent_sleep, ready)
        };
        let sharing = catalog.iter().any(|instance| instance.checked);
        self.sleep_guard.sync(enabled, service_ready && sharing)
    }

    /// Whether the guard currently holds an OS idle-sleep assertion.
    pub(crate) fn sleep_guard_active(&self) -> bool {
        self.sleep_guard.is_held()
    }

    /// The Access origin of the persisted self-hosted binding, regardless of the
    /// selected mode: a dormant enrollment still guards against a silent
    /// `https` -> `http` downgrade on the next enrollment.
    pub(crate) fn bound_standalone_origin(&self) -> Option<String> {
        self.service()
            .configured
            .standalone()
            .map(|server| server.access_origin.clone())
    }

    /// The deployment CA bundle of the connected self-hosted server, if any.
    ///
    /// Only the Standalone journey and its pairing-invitation client consume it;
    /// the Cloud path never sees a self-hosted trust anchor.
    pub(crate) fn standalone_ca(&self) -> Result<Option<Vec<u8>>, String> {
        let service = self.service();
        if service.configured.mode != Mode::Standalone {
            return Ok(None);
        }
        match service.configured.standalone() {
            Some(server) => service::read_standalone_ca(server),
            None => Ok(None),
        }
    }

    /// Serialize an owner sharing mutation with mode switches, sign-out,
    /// Cloud credential changes and relay reconfiguration.
    ///
    /// Every path that changes the selected service or authority holds this
    /// guard, so a toggle cannot validate one authority and then write another
    /// authority's checked set.
    pub(crate) async fn lock_service_ops(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.service_ops.lock().await
    }

    /// Drop any active Standalone pairing attempt and return the epoch of this
    /// clear. Pairing is scoped to the current authority and service selection,
    /// so an authority change, relay edit or sign-out must not leave a
    /// previously issued invitation observable.
    ///
    /// Advancing the epoch invalidates an invitation mint still in flight (an
    /// Access request awaiting its response), so a late response cannot
    /// reinstall an attempt after a cancel, mode switch or sign-out. An
    /// invitation mint must install with the returned epoch: re-reading the
    /// epoch in a second step lets two concurrent attempts capture the same
    /// value, so the older response could overwrite the newer invitation.
    ///
    /// The pending entry is cleared only while this clear still owns the latest
    /// epoch. A clear that lost to a newer clear must not discard the invitation
    /// that newer attempt has already installed.
    pub(crate) fn clear_pending_pairing(&self) -> u64 {
        let router = self
            .runtime()
            .ok()
            .and_then(|runtime| runtime.router().ok());
        self.clear_invitation(router.as_deref())
    }

    /// Drop the displayed Standalone pairing attempt and, when the Host router
    /// is attached, the single-use claim token it registered.
    ///
    /// The pending entry and the router token are invalidated under the
    /// pending-pairing lock, so a claim for the dismissed invitation can never
    /// be auto-approved after the window that displayed it closed. The
    /// completion hook stays installed (its epoch guard makes stale completions
    /// inert) so the Host keeps the owner-window admission policy.
    pub(crate) fn clear_pairing_invitation(&self, router: Option<&HostRouter>) -> u64 {
        self.clear_invitation(router)
    }

    fn clear_invitation(&self, router: Option<&HostRouter>) -> u64 {
        let epoch = self.pairing_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let mut pending = self
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A clear that lost to a newer clear must not discard the invitation
        // (or token) that newer attempt has already installed.
        if self.pairing_epoch.load(Ordering::Acquire) == epoch {
            *pending = None;
            if let Some(router) = router {
                router.set_active_pairing_token(None);
                #[cfg(test)]
                {
                    *self
                        .registered_pairing_token
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
                }
            }
        }
        epoch
    }

    /// The current pairing epoch.
    ///
    /// Mints install with the epoch returned by [`Self::clear_pending_pairing`]
    /// and the completion hook compares against this value, so a completion
    /// that races a close or a newer invitation is ignored instead of
    /// annotating the wrong attempt.
    #[cfg(test)]
    pub(crate) fn pairing_epoch(&self) -> u64 {
        self.pairing_epoch.load(Ordering::Acquire)
    }

    /// Install one minted invitation only if no attempt was invalidated since
    /// `epoch` was captured and the invitation still belongs to `selection`.
    /// Returns false when a cancel, mode switch, relay edit, sign-out or newer
    /// invitation superseded this attempt while Access was replying.
    ///
    /// The service-operation guard serializes the selection check and install
    /// with mode switches, relay edits, sign-out and Cloud credential changes.
    /// A switch that cleared the epoch before awaiting `runtime.reconfigure`
    /// holds this guard until its new selection is installed, so a mint that
    /// started inside that window cannot install an invitation for the old
    /// selection even though its own clear produced the current epoch.
    pub(crate) async fn install_pending_pairing(
        &self,
        epoch: u64,
        selection: &PairingSelection,
        entry: PendingPairing,
    ) -> bool {
        let _guard = self.lock_service_ops().await;
        if self.pairing_selection().as_ref() != Some(selection) {
            return false;
        }
        let mut pending = self
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.pairing_epoch.load(Ordering::Acquire) != epoch {
            return false;
        }
        *pending = Some(entry);
        true
    }

    /// The current Standalone pairing selection, or `None` when the Hub is not
    /// in Standalone mode (including while a switch to Cloud reconfigures).
    pub(crate) fn pairing_selection(&self) -> Option<PairingSelection> {
        let selection = {
            let service = self.service();
            PairingSelection {
                mode: service.configured.mode,
                server: service.configured.standalone().map(StandaloneServerKey::of),
            }
        };
        if selection.mode != Mode::Standalone {
            return None;
        }
        self.hub()
            .ok()
            .is_some_and(|hub| hub.service_status().mode == Some(ServiceMode::Standalone))
            .then_some(selection)
    }

    /// Bind the Host's single-use claim token and owner-window completion hook
    /// to the invitation installed for `epoch`.
    ///
    /// The epoch check, the token registration and the hook installation happen
    /// under the pending-pairing lock, so a cancel or close that advanced the
    /// epoch can never leave an active token (or a stale completion hook) for an
    /// invitation the owner already dismissed.
    pub(crate) fn bind_pairing_invitation(
        &self,
        epoch: u64,
        router: &HostRouter,
        token_hash: String,
        hook: PairingCompletionHook,
    ) -> bool {
        let pending = self
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if pending.is_none() || self.pairing_epoch.load(Ordering::Acquire) != epoch {
            return false;
        }
        router.set_active_pairing_token(Some(token_hash.clone()));
        router.set_pairing_completion_hook(Some(hook));
        #[cfg(test)]
        {
            *self
                .registered_pairing_token
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(token_hash);
        }
        true
    }

    /// Record the paired outcome of the invitation minted at `epoch`.
    ///
    /// The Host calls the completion hook on the relay task that served FINISH.
    /// A completion that races a close, a cancel or a newer invitation no
    /// longer owns the current epoch and is ignored instead of annotating an
    /// invitation the owner never saw approved.
    pub(crate) fn record_paired_outcome_for_epoch(
        &self,
        epoch: u64,
        outcome: PairedOutcome,
    ) -> bool {
        if self.pairing_epoch.load(Ordering::Acquire) != epoch {
            return false;
        }
        let mut pending = self
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match pending.as_mut() {
            Some(entry) => {
                entry.paired = Some(outcome);
                true
            }
            None => false,
        }
    }

    fn selection(&self) -> Result<Selection, String> {
        let service = self.service();
        if service.installation_id.is_empty() {
            return Err("The Hub service is not initialized.".to_string());
        }
        Ok(Selection {
            data_dir: service.data_dir.clone(),
            installation_id: service.installation_id.clone(),
            config: service.configured.clone(),
        })
    }

    pub fn sign_in_status(&self) -> SignInView {
        self.sign_in().view.clone()
    }

    pub fn cancel_cloud_sign_in(&self) {
        let mut pending = self.sign_in();
        if pending.view.state != SignInState::Waiting {
            return;
        }
        pending.generation += 1;
        if let Some(cancel) = pending.cancel.take() {
            cancel.abort();
        }
        pending.view = SignInView::failure(SignInState::Idle, "Sign-in cancelled.");
    }

    pub async fn begin_cloud_sign_in<R: tauri::Runtime>(
        &self,
        app: AppHandle<R>,
        focus_on_completion: bool,
    ) -> Result<(), String> {
        let _guard = self.service_ops.lock().await;
        let _ = self.runtime()?;
        let selection = self.selection()?;
        if selection.config.mode != Mode::Cloud || self.service().account.is_some() {
            return Err("Sign-in requires a signed-out Cloud Hub.".to_string());
        }
        let mut pending = self.sign_in();
        if pending.view.state == SignInState::Waiting {
            return Ok(());
        }
        pending.generation += 1;
        let generation = pending.generation;
        pending.view = SignInView::new(SignInState::Waiting);
        let worker = app.clone();
        pending.cancel = Some(
            tauri::async_runtime::spawn(async move {
                complete_login(worker, selection, generation, focus_on_completion).await;
            })
            .inner()
            .abort_handle(),
        );
        drop(pending);
        changed(&app);
        Ok(())
    }

    pub async fn sign_out_cloud<R: tauri::Runtime>(
        &self,
        app: AppHandle<R>,
    ) -> Result<bool, String> {
        self.sign_out_cloud_with(&|| changed(&app)).await
    }

    async fn sign_out_cloud_with(&self, notify: &(impl Fn() + Sync)) -> Result<bool, String> {
        let _guard = self.service_ops.lock().await;
        self.runtime()?;
        let selection = self.selection()?;
        let client = selection.client();
        self.sign_out_cloud_with_client(notify, &selection, &client)
            .await
    }

    /// Commit a sign-out with an injectable account credential client.
    ///
    /// Callers hold `service_ops`. The durable Keychain deletion runs before
    /// any in-memory, transport or remote state changes: if the OS refuses the
    /// deletion, the owner is still signed in and can retry. The previous order
    /// cleared memory and disabled the Host first and then reported the
    /// Keychain error, so the Hub showed a signed-out owner while the still
    /// valid session remained in the Keychain; the next launch restored it and
    /// silently signed the owner back in.
    async fn sign_out_cloud_with_client(
        &self,
        notify: &(impl Fn() + Sync),
        selection: &Selection,
        client: &AccountClient,
    ) -> Result<bool, String> {
        let runtime = self.runtime()?;
        if selection.config.mode != Mode::Cloud {
            return Err("The Hub is not using Cloud.".to_string());
        }
        // Protect the durable credential first. A failure here leaves the
        // account, transport and remote enrollment exactly as they were.
        client
            .clear()
            .map_err(|error| error.message().to_string())?;
        self.cancel_cloud_sign_in();
        self.clear_pending_pairing();
        // Fence remote traffic before any potentially slow Account Service request.
        let stopped = runtime
            .reconfigure(&selection.installation_id, None, None)
            .await;
        // Cloud stays selected while signed out; the relay is gone, so the
        // canonical state is Stopped rather than a pending or disabled Cloud.
        let _ = runtime.finish_cloud_sync();
        let (account, was_enrolled) = {
            let mut service = self.service();
            let was_enrolled = service.enrolled;
            service.enrolled = false;
            // Sign-out ends the Cloud session's transient operational error;
            // durable configuration damage remains reported.
            service.error = None;
            (service.account.take(), was_enrolled)
        };
        self.sign_in().view = SignInView::default();
        self.sync_sleep_guard();
        notify();

        let has_stored_credential = account.as_ref().is_some_and(|account| {
            service::read_credential(
                &selection.data_dir,
                selection.config.environment,
                account.workspace(),
            )
            .is_some()
        });
        // Erase local credentials even if the Account Service cannot be reached.
        let local_relay =
            service::remove_credential(&selection.data_dir, selection.config.environment);
        let remote = match account {
            Some(account) => {
                // Only ask Cloud to disable this Host when it actually holds an
                // active or persisted enrollment. Signing out after a failed
                // enrollment attempt must not queue a never-enrolled removal.
                let disabled = if was_enrolled || has_stored_credential {
                    match service::enrollment_client(
                        selection.config.environment,
                        &selection.installation_id,
                        (*runtime.identity()).clone(),
                    ) {
                        Ok(host) => host.disable_host(account.bearer()).await.is_ok(),
                        Err(_) => false,
                    }
                } else {
                    true
                };
                client.revoke(&account).await;
                disabled
            }
            None => true,
        };
        stopped?;
        local_relay?;
        Ok(remote)
    }

    pub async fn switch_service_mode<R: tauri::Runtime>(
        &self,
        app: AppHandle<R>,
        mode: &str,
        environment: &str,
    ) -> Result<service::ServiceSettings, String> {
        let mode = Mode::parse(mode)?;
        let environment = CloudEnvironment::parse(environment)?;
        if environment != CloudEnvironment::Production && !service::allow_environment_selection() {
            return Err("Cloud environment selection is available only in debug mode.".to_string());
        }
        let _guard = self.service_ops.lock().await;
        let mut selection = self.selection()?;
        if (selection.config.mode, selection.config.environment) == (mode, environment) {
            return Ok(self.service_settings());
        }
        self.clear_pending_pairing();
        let runtime = self.runtime()?;
        selection.config.mode = mode;
        selection.config.environment = environment;
        service::save_config(&selection.data_dir, &selection.config)?;
        // The newly selected profile is now a valid persisted configuration;
        // durable damage from a previous corrupt file is repaired.
        self.service().config_error = None;
        self.cancel_cloud_sign_in();
        let (account, view) = if mode == Mode::Cloud {
            load_account(&selection)
        } else {
            (None, SignInView::default())
        };
        let signed_in = account.is_some();
        // Switching to Cloud keeps a Standalone enrollment dormant instead of
        // deleting a one-time server-issued secret; switching back reuses it.
        let standalone = match selection.config.profile() {
            Some(service::ServiceProfile::Standalone(server)) if mode == Mode::Standalone => {
                Some(server)
            }
            _ => None,
        };
        let result = runtime
            .reconfigure(&selection.installation_id, None, standalone.as_ref())
            .await;
        // The owner explicitly selected `mode`. A Cloud selection with a
        // restored account is validating/enrolling until its sync settles; a
        // signed-out Cloud or any Standalone selection is settled.
        runtime.select_service(match mode {
            Mode::Cloud => ServiceSelection::cloud(signed_in),
            Mode::Standalone => ServiceSelection::standalone(),
        });
        self.sign_in().view = view;
        {
            let mut service = self.service();
            service.configured = selection.config;
            service.account = account;
            service.enrolled = false;
            // The mode switch bounds the owner-facing identity: a dormant
            // self-hosted enrollment keeps its server-issued name in the
            // persisted profile, but the status of the newly selected mode must
            // name this machine again (a Standalone selection still projects
            // the profile name from `configured`).
            service.host_name = Some(service::host_name());
            service.error = result.as_ref().err().cloned();
        }
        self.cloud_wake.notify_one();
        changed(&app);
        result?;
        Ok(self.service_settings())
    }

    /// Persist a freshly enrolled self-hosted server and start its journey.
    ///
    /// The caller already proved the reachability, redeemed the enrollment token
    /// and completed the WebSocket handshake; this method only commits the
    /// profile, switches the Hub authority to Standalone and installs the
    /// profile-driven transport. A failure to compose the transport keeps the new
    /// configuration (the enrollment is not repeatable) and reports the error so
    /// the owner can fix the CA or server name.
    pub(crate) async fn connect_standalone_server<R: tauri::Runtime>(
        &self,
        app: AppHandle<R>,
        mut server: StandaloneServerConfig,
        ca_pem: Option<&str>,
    ) -> Result<(), String> {
        let _guard = self.service_ops.lock().await;
        let mut selection = self.selection()?;
        let runtime = self.runtime()?;
        // Persist and report the same canonical (normalized, clamped and
        // boundary-trimmed) name the enrollment request sent to Access, so
        // local settings and the peer directory agree. Canonicalization is
        // idempotent: re-running it on an already-canonical profile is a no-op.
        server.display_name = service::normalize_standalone_display_name(&server.display_name)?;
        // A rebind invalidates every invitation minted against the previous
        // server before the new transport can become observable.
        self.clear_pending_pairing();
        self.cancel_cloud_sign_in();
        let previous_ca = selection
            .config
            .standalone
            .as_ref()
            .and_then(|existing| existing.ca_pem_path.clone());
        // Write a new trust bundle to its own durable generation file before
        // the profile commit. The still-active profile's CA is never
        // overwritten or removed until `service.json` names the new profile.
        let staged_ca = match ca_pem {
            Some(ca_pem) => {
                let path = service::save_standalone_ca(&selection.data_dir, ca_pem)?;
                server.ca_pem_path = Some(path.clone());
                Some(path)
            }
            None => {
                server.ca_pem_path = None;
                None
            }
        };
        selection.config.mode = Mode::Standalone;
        selection.config.standalone = Some(server.clone());
        selection.config.legacy_standalone_relay = None;
        if let Err(error) = service::save_config(&selection.data_dir, &selection.config) {
            // `save_config` normally fails before replacing `service.json`, but
            // a post-rename directory flush failure leaves the new file in
            // place. Discard the staged bundle only when the persisted profile
            // does not reference it; the previous profile's CA is never
            // removed on error.
            let staged_is_referenced = staged_ca.as_ref().is_some_and(|staged| {
                service::load_config(&selection.data_dir)
                    .ok()
                    .flatten()
                    .and_then(|config| config.standalone)
                    .and_then(|server| server.ca_pem_path)
                    .is_some_and(|path| path == *staged)
            });
            if !staged_is_referenced {
                if let Some(staged) = staged_ca {
                    service::remove_standalone_ca(&staged);
                }
            }
            return Err(error);
        }
        // `service.json` now names the new profile and its own bundle; only
        // after that commit may the previous profile's CA be removed, and only
        // when this Hub wrote it inside its own private state directory.
        if let Some(previous) = previous_ca.filter(|path| path.starts_with(&selection.data_dir)) {
            if staged_ca.as_deref() != Some(previous.as_path()) {
                service::remove_standalone_ca(&previous);
            }
        }
        // A freshly enrolled and persisted profile repairs durable config
        // damage; a transport composition failure below is a transient relay
        // error that the next successful bind or profile edit clears.
        self.service().config_error = None;
        let result =
            crate::runtime::standalone_journey::bind(&runtime, &selection.installation_id, &server)
                .await;
        {
            let mut service = self.service();
            service.configured = selection.config;
            service.account = None;
            service.enrolled = false;
            service.host_name = Some(server.display_name.clone());
            service.error = result.as_ref().err().cloned();
        }
        self.sign_in().view = SignInView::default();
        self.cloud_wake.notify_one();
        changed(&app);
        result
    }

    /// Clear the self-hosted binding and stop its WebSocket task.
    ///
    /// Standalone stays the selected mode: the Hub is left connected to no server
    /// and does not silently switch to Cloud. The deployment CA bundle is removed
    /// because the next enrollment may trust a different one.
    pub(crate) async fn disconnect_standalone_server<R: tauri::Runtime>(
        &self,
        app: AppHandle<R>,
    ) -> Result<(), String> {
        let _guard = self.service_ops.lock().await;
        let mut selection = self.selection()?;
        if selection.config.mode != Mode::Standalone {
            return Err(
                "Switch to Standalone before disconnecting a self-hosted server.".to_string(),
            );
        }
        let runtime = self.runtime()?;
        self.clear_pending_pairing();
        let removed_ca = selection
            .config
            .standalone
            .as_ref()
            .and_then(|server| server.ca_pem_path.clone());
        selection.config.standalone = None;
        selection.config.legacy_standalone_relay = None;
        service::save_config(&selection.data_dir, &selection.config)?;
        // Disconnecting persists a valid Standalone selection, repairing any
        // durable configuration damage from a previous corrupt file.
        self.service().config_error = None;
        #[cfg(test)]
        self.disconnect_persisted.notify_one();
        // Test-only: hold the in-flight window until the test released it.
        #[cfg(test)]
        let _disconnect_gate = self.disconnect_gate.lock().await;
        let result = crate::runtime::standalone_journey::disconnect(&runtime).await;
        runtime.select_service(ServiceSelection::standalone());
        // Only ever remove a CA file this Hub wrote inside its own private state
        // directory: a hand-edited `service.json` must not turn a disconnect into
        // an arbitrary file deletion.
        if let Some(path) = removed_ca.filter(|path| path.starts_with(&selection.data_dir)) {
            service::remove_standalone_ca(&path);
        }
        {
            let mut service = self.service();
            service.configured = selection.config;
            service.enrolled = false;
            // The self-hosted server issued the previous display name. Once no
            // profile is bound, the owner-facing status must fall back to this
            // machine instead of keeping the disconnected server's name.
            service.host_name = Some(service::host_name());
            service.error = result.as_ref().err().cloned();
        }
        changed(&app);
        result
    }

    /// Update the owner-visible name of the connected self-hosted server and
    /// propagate it to Access via the next `HostReady` summary.
    pub(crate) async fn update_standalone_display_name<R: tauri::Runtime>(
        &self,
        app: AppHandle<R>,
        name: &str,
    ) -> Result<(), String> {
        // Canonical is a fixed point: a trailing space left at the 64-byte
        // clamp boundary is trimmed here, so persisted/settings/router values
        // already equal the HostReady directory and a second pass is stable.
        let name = service::normalize_standalone_display_name(name)?;
        let _guard = self.service_ops.lock().await;
        let mut selection = self.selection()?;
        if selection.config.mode != Mode::Standalone {
            return Err("Switch to Standalone before renaming a self-hosted server.".to_string());
        }
        let Some(server) = selection.config.standalone.as_mut() else {
            return Err("No self-hosted server is connected to this Hub.".to_string());
        };
        server.display_name = name.clone();
        service::save_config(&selection.data_dir, &selection.config)?;
        // Access records the Host directory from `HostReady`; update the live
        // router so the next summary carries the new name.
        if let Ok(runtime) = self.runtime() {
            runtime.set_host_directory(&name, service::os_family());
        }
        {
            let mut service = self.service();
            service.configured = selection.config;
            service.host_name = Some(name);
            // Renaming re-saves a valid configuration file, repairing a
            // config-load error. It does not recompose the relay, so a runtime
            // startup error remains on the Runtime and stays projected.
            service.config_error = None;
        }
        changed(&app);
        Ok(())
    }

    pub async fn retry_cloud<R: tauri::Runtime>(&self, app: AppHandle<R>) -> Result<(), String> {
        let _guard = self.service_ops.lock().await;
        if self.service().account.is_some() {
            if let Ok(runtime) = self.runtime() {
                // An owner-forced retry is an in-flight validation: report
                // Connecting until its outcome is known rather than leaving a
                // stale Relay offline mark while the request runs.
                runtime.mark_cloud_pending();
                changed(&app);
            }
        }
        let result = self.sync_cloud(&|| changed(&app), true, true).await;
        if result.is_err() {
            // A failure before the sync body (for example a missing selection)
            // must still settle the pending mark so the tray never stays on
            // Connecting forever.
            if let Ok(runtime) = self.runtime() {
                if runtime.finish_cloud_sync() {
                    changed(&app);
                }
            }
        }
        result
    }

    /// Revalidate the native App session and replace a missing or refused
    /// relay credential without making the user repeat browser sign-in.
    async fn sync_cloud(
        &self,
        notify: &(impl Fn() + Sync),
        refresh: bool,
        force: bool,
    ) -> Result<(), String> {
        let selection = self.selection()?;
        let client = selection.client();
        self.sync_cloud_with_client(notify, refresh, force, &client)
            .await
    }

    async fn sync_cloud_with_client(
        &self,
        notify: &(impl Fn() + Sync),
        refresh: bool,
        force: bool,
        client: &AccountClient,
    ) -> Result<(), String> {
        let runtime = self.runtime()?;
        let selection = self.selection()?;
        let Some(mut account) = self.service().account.clone() else {
            return Ok(());
        };
        let expected = account.clone();
        let rejected = runtime.credential_rejected();
        let repair = rejected || !self.service().enrolled;
        if !refresh && !repair && !account.expired() {
            return Ok(());
        }

        let revalidated = client.revalidate(&mut account).await;
        if !cloud_account_is_current(self.service().account.as_ref(), &expected) {
            return Ok(());
        }
        if let Err(error) = revalidated {
            if error == auth::Error::Expired {
                return self.expire(notify, &selection, &runtime, client).await;
            }
            if repair || force {
                self.settle_cloud_error(notify, &runtime, Some(error.message().to_string()));
            } else {
                // A periodic refresh that fails keeps any existing transient
                // error, but still settles a pending validation as failed.
                self.finish_cloud_operation(notify, &runtime);
            }
            return Err(error.message().to_string());
        }
        if self
            .service()
            .account
            .as_ref()
            .is_some_and(|current| current.changed(&account))
        {
            if let Err(error) = client.save(&account) {
                // A Keychain write failure is transient: the next successful
                // save (or a valid refresh that no longer needs a save) clears
                // it. Durable configuration damage is not touched.
                self.settle_cloud_error(notify, &runtime, Some(error.message().to_string()));
                return Err(error.message().to_string());
            }
            self.service().account = Some(account.clone());
            notify();
        }

        if !repair && !force {
            // Successful authenticated revalidation is recovery: clear a
            // transient failure left by an earlier forced retry or save, and
            // settle any pending validation. Durable config damage remains in
            // `config_error` until a valid save repairs the file.
            self.set_service_error(notify, None);
            self.finish_cloud_operation(notify, &runtime);
            return Ok(());
        }
        if rejected {
            self.service().enrolled = false;
            if let Err(error) =
                service::remove_credential(&selection.data_dir, selection.config.environment)
            {
                self.settle_cloud_error(notify, &runtime, Some(error.clone()));
                return Err(error);
            }
        }
        let cached = service::read_credential(
            &selection.data_dir,
            selection.config.environment,
            account.workspace(),
        )
        .filter(|credential| AuthorityId::parse(credential.authority()).is_ok());
        let credential = match cached {
            Some(credential) => credential,
            None => {
                let host = match service::enrollment_client(
                    selection.config.environment,
                    &selection.installation_id,
                    (*runtime.identity()).clone(),
                ) {
                    Ok(host) => host,
                    Err(error) => {
                        self.settle_cloud_error(notify, &runtime, Some(error.clone()));
                        return Err(error);
                    }
                };
                let probes = match host.fetch_candidates_with_bearer(account.bearer()).await {
                    Ok(candidates) if !candidates.is_empty() => {
                        host.probe_candidates(&candidates).await
                    }
                    _ => Vec::new(),
                };
                let credential = match host
                    .enroll_with_bearer_and_probes(account.bearer(), account.workspace(), &probes)
                    .await
                {
                    Ok(credential) => credential,
                    Err(CloudError::Unauthorized) => {
                        return self.expire(notify, &selection, &runtime, client).await;
                    }
                    Err(error) => {
                        let error = enrollment_error_message(&error).to_string();
                        self.settle_cloud_error(notify, &runtime, Some(error.clone()));
                        return Err(error);
                    }
                };
                if let Err(error) = service::save_credential(
                    &selection.data_dir,
                    selection.config.environment,
                    &credential,
                ) {
                    self.settle_cloud_error(notify, &runtime, Some(error.clone()));
                    return Err(error);
                }
                credential
            }
        };
        self.clear_pending_pairing();
        let result = runtime
            .reconfigure(&selection.installation_id, Some(&credential), None)
            .await;
        self.service().enrolled = result.is_ok();
        if result.is_err() {
            if let Err(error) =
                service::remove_credential(&selection.data_dir, selection.config.environment)
            {
                self.settle_cloud_error(notify, &runtime, Some(error.clone()));
                return Err(error);
            }
        }
        // On success `reconfigure` already recorded the selected Cloud relay
        // and cleared any pending marker; on failure the selection settles to
        // Cloud/Stopped with the transient relay error.
        self.settle_cloud_error(notify, &runtime, result.as_ref().err().cloned());
        notify();
        result
    }

    async fn expire(
        &self,
        notify: &(impl Fn() + Sync),
        selection: &Selection,
        runtime: &Arc<Runtime>,
        client: &AccountClient,
    ) -> Result<(), String> {
        self.clear_pending_pairing();
        let stopped = runtime
            .reconfigure(&selection.installation_id, None, None)
            .await;
        // The session expired: Cloud stays selected but the relay is gone, so
        // the canonical state is Stopped (signed out/expired), not Connecting.
        let _ = runtime.finish_cloud_sync();
        let relay = service::remove_credential(&selection.data_dir, selection.config.environment);
        let account = client.clear().map_err(|error| error.message().to_string());
        {
            let mut service = self.service();
            service.account = None;
            service.enrolled = false;
            // Only the transient operational error clears on expiry; durable
            // configuration damage remains reported.
            service.error = None;
        }
        self.sign_in().view =
            SignInView::failure(SignInState::Expired, auth::Error::Expired.message());
        notify();
        stopped.and(relay).and(account)
    }

    /// Set or clear the transient Cloud/relay operational error. Durable
    /// configuration damage lives in `config_error` and is never changed here.
    fn set_service_error(&self, notify: &(impl Fn() + Sync), error: Option<String>) {
        let mut service = self.service();
        if service.error != error {
            service.error = error;
            drop(service);
            notify();
        }
    }

    /// Settle an in-flight Cloud validation without recording an error.
    fn finish_cloud_operation(&self, notify: &(impl Fn() + Sync), runtime: &Runtime) {
        if runtime.finish_cloud_sync() {
            notify();
        }
    }

    /// Record a transient Cloud failure and settle the pending validation.
    fn settle_cloud_error(
        &self,
        notify: &(impl Fn() + Sync),
        runtime: &Runtime,
        error: Option<String>,
    ) {
        self.set_service_error(notify, error);
        self.finish_cloud_operation(notify, runtime);
    }

    /// Stop remote admission and release the Host lock. Local agent processes
    /// are not ours to stop.
    pub fn shutdown(&self) {
        // An idle-sleep assertion must never outlive the Hub process.
        self.sleep_guard.release();
        if let Some(runtime) = self.take_runtime() {
            runtime.shutdown();
        }
    }

    /// Quit-path variant that awaits the bounded transport close before the
    /// process exits. The synchronous `shutdown` remains for non-interactive
    /// process exit and tests, where blocking on the runtime is unsafe.
    pub async fn shutdown_gracefully(&self) {
        self.sleep_guard.release();
        if let Some(runtime) = self.take_runtime() {
            runtime.shutdown_gracefully().await;
        }
    }

    fn take_runtime(&self) -> Option<Arc<Runtime>> {
        self.cancel_cloud_sign_in();
        self.runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

fn changed<R: tauri::Runtime>(app: &AppHandle<R>) {
    if let Some(state) = app.try_state::<AppState>() {
        state.sync_sleep_guard();
    }
    let _ = app.emit("hub-state-changed", ());
}

async fn complete_login<R: tauri::Runtime>(
    app: AppHandle<R>,
    selection: Selection,
    generation: u64,
    focus_on_completion: bool,
) {
    let state = app.state::<AppState>();
    let client = selection.client();
    let result = client
        .login(|url| {
            let mut pending = state.sign_in();
            if pending.generation != generation {
                return Err(auth::Error::Timeout);
            }
            let open = crate::commands::open_external_url(url.clone());
            pending.view = SignInView {
                state: SignInState::Waiting,
                url: Some(url),
                error: open
                    .err()
                    .map(|_| "Could not open the browser. Use the sign-in link.".to_string()),
            };
            drop(pending);
            changed(&app);
            Ok(())
        })
        .await;
    finish_login(
        &app,
        state.inner(),
        &client,
        generation,
        focus_on_completion,
        result,
    )
    .await;
}

/// Commit one resolved browser sign-in and run the post-login Cloud sync.
///
/// The commit and the sync run under a single service-operation guard, so a
/// concurrent sign-out, mode switch or relay change can never interleave
/// between them. The guard is acquired exactly once: `tokio::sync::Mutex` is
/// not reentrant, and shadowing a guard does not drop it before the end of the
/// scope, so re-acquiring it for the sync would deadlock this worker while
/// holding the lock.
async fn finish_login<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    client: &AccountClient,
    generation: u64,
    focus_on_completion: bool,
    result: Result<Account, auth::Error>,
) {
    let _guard = state.service_ops.lock().await;
    {
        let mut pending = state.sign_in();
        if pending.generation != generation {
            return;
        }
        pending.cancel = None;
        let account = match result {
            Ok(success) => success,
            Err(error) => {
                pending.view = SignInView::failure(SignInState::Error, error.message());
                changed(app);
                return;
            }
        };
        if let Err(error) = client.save(&account) {
            pending.view = SignInView::failure(SignInState::Error, error.message());
            changed(app);
            return;
        }
        state.service().account = Some(account);
        pending.view = SignInView::new(SignInState::SignedIn);
    }
    // The account is now signed in and the post-login sync is about to
    // validate/enroll it. Mark the Cloud service as pending before the first
    // state notification so the tray never samples the placeholder authority
    // as Disabled (Relay offline + alert mark) during a normal sign-in.
    if let Ok(runtime) = state.runtime() {
        runtime.mark_cloud_pending();
    }
    changed(app);
    if focus_on_completion {
        if let Some(window) = app.get_webview_window("settings") {
            let _ = window.set_focus();
        }
    }
    // The guard taken above already covers this sync. Re-acquiring would
    // deadlock: `tokio::sync::Mutex` is not reentrant and shadowing a guard
    // does not drop it before the end of the scope.
    let _ = state
        .sync_cloud_with_client(&|| changed(app), false, false, client)
        .await;
}

fn load_account(selection: &Selection) -> (Option<Account>, SignInView) {
    let client = selection.client();
    match client.load() {
        Ok(Some(account)) => (Some(account), SignInView::new(SignInState::SignedIn)),
        Ok(None) => (None, SignInView::default()),
        Err(auth::Error::Expired) => {
            let _ = client.clear();
            let _ = service::remove_credential(&selection.data_dir, selection.config.environment);
            (
                None,
                SignInView::failure(SignInState::Expired, auth::Error::Expired.message()),
            )
        }
        Err(error) => (
            None,
            SignInView::failure(SignInState::Error, error.message()),
        ),
    }
}

/// Open the Hub in its own state namespace, without blocking startup on Cloud.
///
/// Every failure after this point (a damaged identity file, an unusable state
/// directory, a lost selection, an authority that cannot be bound) is
/// published through [`AppState::set_startup_error`] and leaves the tray and
/// its Settings window running. Returning `Err` from Tauri's setup hook instead
/// aborted the whole application, so an owner with a damaged `installation-id`
/// or Host identity seed never saw which file was damaged or how to recover it.
pub fn initialize<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<(), Box<dyn std::error::Error>> {
    let state = app.state::<AppState>();
    let data_dir = match std::env::var_os("WHALEREIN_HUB_STATE_DIR") {
        Some(path) => std::path::PathBuf::from(path),
        None => match app.path().app_data_dir() {
            Ok(path) => path,
            Err(error) => {
                state.set_startup_error(format!("the Hub state directory is unavailable: {error}"));
                return Ok(());
            }
        },
    };
    // Record the resolved directory before any fallible step so the tray's
    // Open Logs Folder action can still find prior logs under
    // `<data_dir>/host/logs` when a later startup step fails.
    state.set_data_dir(&data_dir);
    if let Err(error) = create_private_directory(&data_dir) {
        state.set_startup_error(format!(
            "the Hub state directory could not be prepared: {error}"
        ));
        return Ok(());
    }
    let hub = match Hub::open(HubConfig::new(data_dir.join("host"))) {
        Ok(hub) => hub,
        Err(error) => {
            report_startup_error(
                state.inner(),
                &data_dir,
                format!("the Hub service could not start: {error}"),
            );
            return Ok(());
        }
    };
    let close = Arc::clone(&hub);
    if let Err(error) = initialize_service(app, state.inner(), &data_dir, hub) {
        // The service was never published: release the single-writer lock and
        // keep the tray alive on the error surface.
        close.close();
        report_startup_error(
            state.inner(),
            &data_dir,
            format!("the Hub could not start: {error}"),
        );
    }
    Ok(())
}

/// Publish one startup failure through `ServiceSettings.error` and the runtime
/// accessors, keeping the persisted selection visible where it is readable.
fn report_startup_error(state: &AppState, data_dir: &std::path::Path, error: String) {
    // A damaged identity file must not turn an enrolled Standalone Hub into
    // the Cloud sign-in screen: show the mode the owner actually persisted.
    if let Ok(Some(config)) = service::load_config(data_dir) {
        state.service().configured = config;
    }
    state.set_startup_error(error);
}

/// Startup body once the Hub store is open. Any error is returned to
/// [`initialize`] instead of escaping Tauri's setup hook.
fn initialize_service<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    data_dir: &std::path::Path,
    hub: Arc<Hub>,
) -> Result<(), String> {
    let installation_id = installation_id(data_dir).map_err(|error| {
        format!(
            "{error}. The damaged file is installation-id in the Hub state directory; \
             restore it from a backup, or remove it to start with a new Host identity \
             (existing Cloud sign-in and pairings will not carry over)."
        )
    })?;
    let placeholder_authority = AuthorityId::standalone(&installation_id).map_err(|error| {
        format!(
            "the stored installation id cannot be used as a Host id: {error}. Fix or \
             restore the installation-id file in the Hub state directory before retrying."
        )
    })?;
    let (config, initial, error, preserved_authority) = match service::load_config(data_dir) {
        Ok(Some(config)) => (config, false, None, None),
        Ok(None) => {
            // An existing Standalone installation can predate service.json.
            let mode = if hub
                .authority()
                .is_some_and(|binding| binding.mode == ServiceMode::Standalone)
            {
                Mode::Standalone
            } else {
                Mode::Cloud
            };
            (
                ServiceConfig {
                    mode,
                    ..ServiceConfig::default()
                },
                true,
                None,
                None,
            )
        }
        Err(error) => {
            // A corrupt or missing `service.json` did not erase the Hub's own
            // durable state. A persisted self-hosted authority that is not the
            // installation-id placeholder proves the owner was enrolled with a
            // self-hosted server; falling back to the default Cloud selection
            // would silently run (and possibly reconnect or enroll) a
            // different profile than the one whose settings were lost. Keep
            // Standalone selected while reporting the loss, so the owner can
            // re-enroll or switch modes deliberately, and keep that authority
            // binding so a second launch still recognizes the Standalone
            // installation instead of degrading to the placeholder.
            let persisted_standalone = hub.authority().filter(|binding| {
                binding.mode == ServiceMode::Standalone
                    && binding.authority != placeholder_authority
            });
            let mode = if persisted_standalone.is_some() {
                Mode::Standalone
            } else {
                Mode::Cloud
            };
            (
                ServiceConfig {
                    mode,
                    ..ServiceConfig::default()
                },
                false,
                Some(error),
                persisted_standalone.map(|binding| binding.authority),
            )
        }
    };
    let selected = Selection {
        data_dir: data_dir.to_path_buf(),
        installation_id,
        config,
    };
    let (account, view) = if selected.config.mode == Mode::Cloud {
        load_account(&selected)
    } else {
        (None, SignInView::default())
    };
    if initial {
        // Persist the fresh Cloud selection before opening its local-only
        // authority so a later startup keeps the same mode.
        service::save_config(&selected.data_dir, &selected.config)?;
    }
    let standalone = match selected.config.profile() {
        Some(service::ServiceProfile::Standalone(server)) => Some(server),
        _ => None,
    };
    // A lost selection keeps the self-hosted authority the Hub store restored
    // (there is no profile left to derive it from); every other startup binds
    // the configured profile's authority or the installation-id placeholder.
    if preserved_authority.is_none() {
        let standalone_authority_key = standalone
            .as_ref()
            .map(|server| server.authority_id.as_str())
            .filter(|id| !id.trim().is_empty())
            .unwrap_or(&selected.installation_id);
        let authority = AuthorityId::standalone(standalone_authority_key).map_err(|error| {
            format!("the configured self-hosted authority is unusable: {error}")
        })?;
        hub.set_authority(authority, ServiceMode::Standalone)
            .map_err(|error| error.to_string())?;
    }
    let identity = Arc::new(load_host_identity(&selected.data_dir).map_err(|error| {
        format!(
            "{error}. The damaged file is host-identity-seed-v1 in the Hub state directory; \
             restore it from a backup before retrying."
        )
    })?);
    let builtins = register_builtin_adapters(&hub, app);
    state.products().set_dsh(builtins.dsh);
    state.products().set_opencode(builtins.opencode);
    let fingerprint = identity.fingerprint();
    // The persisted selection is authoritative even while the Hub's local
    // state placeholder authority is Standalone: a signed-in Cloud launch is
    // validating/enrolling (Connecting) until the first sync settles, while a
    // signed-out Cloud launch is settled (Stopped), never Disabled.
    let selection = match selected.config.mode {
        Mode::Cloud => ServiceSelection::cloud(account.is_some()),
        Mode::Standalone => ServiceSelection::standalone(),
    };
    let runtime = Runtime::start(
        hub,
        identity,
        None,
        &selected.installation_id,
        standalone.as_ref(),
        selection,
    );
    // Only a damaged or missing `service.json` (or another configuration-load
    // failure) is a durable config-file error. A startup relay that cannot be
    // composed stays on the Runtime (`startup_error`) and is projected through
    // `AppState::service_settings` until a successful reconfigure/rebind clears
    // it; a preference save repairs the file but must not hide the relay error.
    let config_error = error;
    *state.service() = ServiceRuntime {
        data_dir: selected.data_dir,
        installation_id: selected.installation_id,
        host_name: Some(
            standalone
                .as_ref()
                .map(|server| server.display_name.clone())
                .unwrap_or_else(service::host_name),
        ),
        fingerprint: Some(fingerprint),
        configured: selected.config,
        account,
        enrolled: false,
        config_error,
        error: None,
    };
    state.sign_in().view = view;
    state.set_runtime(runtime);

    let app = app.clone();
    tauri::async_runtime::spawn(async move { monitor_cloud(app).await });
    Ok(())
}

async fn monitor_cloud<R: tauri::Runtime>(app: AppHandle<R>) {
    let mut last_refresh = None;
    loop {
        let state = app.state::<AppState>();
        if state.runtime().is_err() {
            return;
        }
        let refresh =
            last_refresh.is_none_or(|time: Instant| time.elapsed() >= Duration::from_secs(30));
        if let Ok(_guard) = state.service_ops.try_lock() {
            let signed_in = state.service().account.is_some();
            let _ = state.sync_cloud(&|| changed(&app), refresh, false).await;
            if refresh && signed_in {
                last_refresh = Some(Instant::now());
            }
        }
        tokio::select! {
            _ = state.cloud_wake.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
}

/// The App Server adapters resolved from this build's bundled plugins.
///
/// Each slot degrades independently: a missing or unusable bundle for one
/// product must not stop the other products from registering.
struct BuiltinAdapters {
    dsh: Option<Arc<whalerein_hub_dsh::DshAdapter>>,
    opencode: Option<Arc<whalerein_hub_opencode::OpencodeAdapter>>,
}

/// Register the adapters shipped with this build.
///
/// Production connectors register here. No dynamic loading and no branch on a
/// product key exists outside this composition point.
fn register_builtin_adapters<R: tauri::Runtime>(
    hub: &Arc<Hub>,
    app: &tauri::AppHandle<R>,
) -> BuiltinAdapters {
    let state_dir = hub.config().state_dir.clone();

    let codex =
        whalerein_hub_codex::CodexAdapter::new(whalerein_hub_codex::CodexAdapterConfig::default());
    let _ = hub.register_adapter(Arc::new(codex));

    // ACP agents (Antigravity first) are discovered from the filesystem, so the
    // adapter is always registered: `discover()` returns no candidate when no
    // agent is installed and no `acp-agents.json` is configured.
    let acp = whalerein_hub_acp::AcpAdapter::new(whalerein_hub_acp::AcpConfig {
        data_dir: Some(state_dir.clone()),
        ..whalerein_hub_acp::AcpConfig::default()
    });
    let _ = hub.register_adapter(Arc::new(acp));

    BuiltinAdapters {
        dsh: register_dsh_adapter(hub, app, &state_dir),
        opencode: register_opencode_adapter(hub, app, &state_dir),
    }
}

fn register_dsh_adapter<R: tauri::Runtime>(
    hub: &Arc<Hub>,
    app: &tauri::AppHandle<R>,
    state_dir: &std::path::Path,
) -> Option<Arc<whalerein_hub_dsh::DshAdapter>> {
    let bundle_dir = dsh_bundle_dir(app).unwrap_or_else(|| state_dir.join("dsh-app-server"));
    if !bundle_dir.exists() {
        return None;
    }
    let mut config = whalerein_hub_dsh::DshConfig::new(bundle_dir);
    config.bundle_cache = Some(state_dir.join("dsh-app-server-bundles"));
    if let Some(bin) = dsh_bin_override() {
        config = config.with_dsh_bin(bin);
    }
    let dsh = Arc::new(whalerein_hub_dsh::DshAdapter::new(config).ok()?);
    let _ = hub.register_adapter(dsh.clone());
    Some(dsh)
}

fn register_opencode_adapter<R: tauri::Runtime>(
    hub: &Arc<Hub>,
    app: &tauri::AppHandle<R>,
    state_dir: &std::path::Path,
) -> Option<Arc<whalerein_hub_opencode::OpencodeAdapter>> {
    let bundle_dir =
        opencode_bundle_dir(app).unwrap_or_else(|| state_dir.join("opencode-app-server"));
    if !bundle_dir.exists() {
        return None;
    }
    let config = whalerein_hub_opencode::config(bundle_dir)
        .with_restart_marker_dir(state_dir.join("opencode-app-server-state"));
    let adapter = Arc::new(whalerein_hub_opencode::OpencodeAdapter::new(config).ok()?);
    let _ = hub.register_adapter(adapter.clone());
    Some(adapter)
}

/// Read or create the durable installation id.
///
/// The id is the Host id peers pair with and it scopes the OS credential-store
/// account key. An existing file is therefore authoritative: a file that
/// cannot be read, is not UTF-8 text, or holds only whitespace is damage (a
/// crash during an in-place write could leave it empty), never a fresh
/// install. Reporting the damage instead of silently replacing it keeps the
/// Host identity and the owner's sign-in and pairings from being stranded. A
/// new id is written atomically so a crash cannot leave the empty or partial
/// file that the old in-place write could produce.
fn installation_id(dir: &std::path::Path) -> Result<String, Box<dyn std::error::Error>> {
    let path = dir.join("installation-id");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            use rand::RngCore;
            let mut bytes = [0u8; 16];
            rand::rng().fill_bytes(&mut bytes);
            let value = hex::encode(bytes);
            service::write_private_atomic(&path, format!("{value}\n").as_bytes())
                .map_err(|error| format!("stored installation id could not be stored: {error}"))?;
            return Ok(value);
        }
        Err(error) => {
            return Err(format!("stored installation id could not be read: {error}").into());
        }
    };
    let value =
        std::str::from_utf8(&bytes).map_err(|_| "stored installation id is not valid UTF-8")?;
    let value = value.trim();
    if value.is_empty() {
        return Err("stored installation id is empty".into());
    }
    Ok(value.to_string())
}

/// Resolve an explicit DSH CLI executable override from the environment.
fn dsh_bin_override() -> Option<String> {
    std::env::var("WHALEREIN_DSH_BIN")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Resolve the packaged DSH App Server, an explicit override, or the
/// development checkout.
fn dsh_bundle_dir<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Option<std::path::PathBuf> {
    use tauri::Manager;
    if let Ok(path) = app
        .path()
        .resolve("dsh-app-server", tauri::path::BaseDirectory::Resource)
    {
        if path.join("package.json").exists() {
            return Some(path);
        }
    }
    if let Some(path) = std::env::var_os("WHALEREIN_DSH_BUNDLE").map(std::path::PathBuf::from) {
        if path.join("package.json").exists() {
            return Some(path);
        }
    }
    let development = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../host/plugins/dsh-app-server");
    if development.join("package.json").exists() {
        return Some(development);
    }
    None
}

/// The single-file OpenCode plugin shipped beside the Hub.
const OPENCODE_BUNDLE_FILE: &str = "whalerein-opencode-app-server.mjs";

/// Resolve the packaged OpenCode App Server bundle, an explicit override, or
/// the development build output.
///
/// The OpenCode plugin is a single `.mjs` file, so unlike DSH the bundle
/// directory is identified by that file rather than a package manifest.
fn opencode_bundle_dir<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Option<std::path::PathBuf> {
    use tauri::Manager;
    if let Ok(path) = app
        .path()
        .resolve("opencode-app-server", tauri::path::BaseDirectory::Resource)
    {
        if path.join(OPENCODE_BUNDLE_FILE).exists() {
            return Some(path);
        }
    }
    if let Some(path) = std::env::var_os("WHALEREIN_OPENCODE_BUNDLE").map(std::path::PathBuf::from)
    {
        if path.join(OPENCODE_BUNDLE_FILE).exists() {
            return Some(path);
        }
    }
    let development = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../host/plugins/opencode-app-server/dist");
    if development.join(OPENCODE_BUNDLE_FILE).exists() {
        return Some(development);
    }
    None
}

pub(crate) fn next_route_generation(dir: &std::path::Path) -> Result<u64, String> {
    let path = dir.join("cloud-route-generation");
    let current = match std::fs::read_to_string(&path) {
        Ok(text) => text.trim().parse::<u64>().map_err(|_| {
            "The Cloud route generation counter is corrupt. Restore its previous numeric value before connecting to Cloud.".to_string()
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => {
            return Err(format!(
                "The Cloud route generation counter could not be read: {error}"
            ))
        }
    };
    let next = current.saturating_add(1);
    create_private_directory(dir)?;
    // Replace the durable counter atomically: an in-place truncate could leave
    // an empty or partial file after a crash, and the next start would reset
    // the route generation to 1 instead of keeping it monotonic.
    service::write_private_atomic(&path, format!("{next}\n").as_bytes())?;
    Ok(next)
}

/// Create (or tighten) a directory that holds Host identity and history.
///
/// The state directory may contain plaintext conversation history, sealed
/// attachment keys and the Host private key. It is private to the current
/// user even when the installer or a previous version created it with the
/// process umask. Windows inherits the user's profile ACL.
fn create_private_directory(dir: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| "Host state directory permissions could not be secured".to_string())?;
    }
    Ok(())
}

/// Write a private file in place with its final mode already in place.
///
/// Test-only helper: production state writes use
/// [`service::write_private_atomic`] so a crash cannot leave a partial file.
/// The file is truncated only after the mode is tightened; a failed `chmod` is
/// an error, never ignored.
#[cfg(test)]
fn write_private_file(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        if path.exists() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .map_err(|_| "Host state file permissions could not be secured".to_string())?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(0o600);
        let mut file = options
            .open(path)
            .map_err(|_| "Host state file could not be stored".to_string())?;
        // The process umask narrows but never widens the requested mode; make
        // the final mode explicit even if the file already existed.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|_| "Host state file permissions could not be secured".to_string())?;
        file.write_all(bytes)
            .map_err(|_| "Host state file could not be stored".to_string())?;
        file.sync_all()
            .map_err(|_| "Host state file could not be stored".to_string())?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes).map_err(|_| "Host state file could not be stored".to_string())
    }
}

fn load_host_identity(data_dir: &std::path::Path) -> Result<HostIdentity, String> {
    let path = data_dir.join("host-identity-seed-v1");
    match std::fs::read(&path) {
        Ok(bytes) => {
            let bytes = zeroize::Zeroizing::new(bytes);
            let key: [u8; 32] = bytes
                .as_slice()
                .try_into()
                .map_err(|_| "stored Host identity seed has the wrong length".to_string())?;
            let key = zeroize::Zeroizing::new(key);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(
                    |_| "stored Host identity permissions could not be secured".to_string(),
                )?;
            }
            HostIdentity::from_private(*key)
                .map_err(|_| "stored Host identity seed is unusable".to_string())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let identity = HostIdentity::generate();
            // The seed is the long-lived Host identity: replace it atomically so
            // a crash during first-run creation cannot leave a partial seed
            // that the next start reports as unreadable.
            service::write_private_atomic(&path, identity.private_key())?;
            Ok(identity)
        }
        Err(_) => Err("Host identity seed could not be read".into()),
    }
}

fn enrollment_error_message(error: &CloudError) -> &'static str {
    match error {
        CloudError::EnrollmentRejected(EnrollmentRejection::HostQuotaExceeded) => {
            "Host limit reached for this account. Remove an unused Hub in Cloud Console to connect this one."
        }
        CloudError::EnrollmentRejected(EnrollmentRejection::EnrollmentPaused) => {
            "New Hub enrollment is currently paused for this account."
        }
        CloudError::EnrollmentRejected(EnrollmentRejection::HostAlreadyBound) => {
            "This Hub is already linked to another workspace."
        }
        CloudError::EnrollmentRejected(EnrollmentRejection::RemovalPending) => {
            "This Hub is still being removed from Cloud. Retrying automatically."
        }
        CloudError::EnrollmentRejected(EnrollmentRejection::ReauthenticationRequired) => {
            "This Hub was removed from Cloud. Sign out and sign in again to reconnect."
        }
        _ => "Could not connect this Hub to Cloud. Retrying automatically.",
    }
}

#[cfg(all(test, target_os = "macos", feature = "cloud-e2e"))]
#[path = "cloud_journey.rs"]
mod cloud_journey;

#[cfg(test)]
impl AppState {
    /// Build state whose sleep guard uses an injected backend, so a test never
    /// touches a real OS power assertion.
    pub(crate) fn new_with_sleep_backend(
        backend: Arc<dyn crate::sleep_guard::SleepBackend>,
    ) -> Self {
        Self::with_sleep_guard(Arc::new(SleepGuard::new(backend)))
    }

    /// Replace the persisted service selection for a test.
    pub(crate) fn set_service_runtime(&self, runtime: ServiceRuntime) {
        *self.service() = runtime;
    }

    /// Drive the in-memory sign-in attempt into an exact state.
    pub(crate) fn set_sign_in_view(&self, view: SignInView, generation: u64) {
        let mut pending = self.sign_in();
        pending.view = view;
        pending.generation = generation;
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::{create_private_directory, write_private_file};

    #[tokio::test]
    async fn cancelling_sign_in_aborts_the_attempt_and_clears_the_browser_prompt() {
        use super::{AppState, SignInState, SignInView};

        let state = AppState::new();
        let task = tokio::spawn(std::future::pending::<()>());
        {
            let mut pending = state.sign_in();
            pending.generation = 41;
            pending.cancel = Some(task.abort_handle());
            pending.view = SignInView {
                state: SignInState::Waiting,
                url: Some("https://example.test/device".to_string()),
                error: None,
            };
        }

        state.cancel_cloud_sign_in();
        assert!(task.await.unwrap_err().is_cancelled());
        let pending = state.sign_in();
        assert_eq!(pending.generation, 42);
        assert_eq!(
            pending.view,
            SignInView::failure(SignInState::Idle, "Sign-in cancelled.")
        );
    }

    #[cfg(unix)]
    #[test]
    fn hub_state_is_private_to_the_current_user() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("whalerein-hub-state-{}", std::process::id()));
        let dir = root.join("state");
        create_private_directory(&dir).unwrap();
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let secret = dir.join("host-identity-seed-v1");
        write_private_file(&secret, b"secret\n").unwrap();
        assert_eq!(
            std::fs::metadata(&secret).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read(&secret).unwrap(), b"secret\n");

        // Rewriting must keep the private mode even if it was widened.
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private_file(&secret, b"next\n").unwrap();
        assert_eq!(
            std::fs::metadata(&secret).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read(&secret).unwrap(), b"next\n");

        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(test)]
mod harness_tests {
    use super::*;
    #[cfg(target_os = "macos")]
    use crate::test_support::keychain_lock;
    use crate::test_support::{env_lock, standalone_app, MockApp};

    /// Scripted HTTP reply for a fake Account Service `/me` endpoint.
    type MeReply = (u16, String);

    /// Serialize one valid native session for `/me`, optionally overriding its
    /// expiry so a test can force the sliding-renewal save path.
    fn session_body(expires_at: Option<u64>) -> String {
        let mut value =
            serde_json::to_value(crate::auth::test_account("owner@example.test")).unwrap();
        if let Some(expires_at) = expires_at {
            value["session"]["expiresAt"] = serde_json::json!(expires_at);
        }
        value["session"].to_string()
    }

    fn expiry_after(seconds: u64) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + seconds
    }

    fn memory_account_client(origin: String) -> AccountClient {
        AccountClient::new(
            CloudEnvironment::Production,
            crate::test_support::INSTALLATION,
        )
        .with_api_origin(origin)
        .with_secret_store(std::sync::Arc::new(
            whalerein_cloud_account::secrets::MemorySecretStore::new(),
        ))
    }

    /// Serve one `GET /api/v1/client/me` reply per entry, in order.
    async fn serve_me_sequence(replies: Vec<MeReply>) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for (status, body) in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut reader = tokio::io::BufReader::new(&mut stream);
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                drop(reader);
                let reason = match status {
                    200 => "OK",
                    503 => "Service Unavailable",
                    _ => "Error",
                };
                let reply = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
                drop(stream);
            }
        });
        (origin, server)
    }

    /// One valid cached Cloud relay credential for the repair path.
    fn cached_relay_credential() -> whalerein_hub::cloud::RelayCredential {
        whalerein_hub::cloud::RelayCredential {
            ws_url: "ws://127.0.0.1:1".to_string(),
            username: "host".to_string(),
            password: "fixture".to_string(),
            node_id: "node".to_string(),
            incarnation: "1".to_string(),
            authority_public_key: "A".repeat(43),
            access_origin: "https://access.example".to_string(),
            issuer: "https://cloud.example".to_string(),
            workspace_id: "workspace-test".to_string(),
            region: "test".to_string(),
            service: "official-production".to_string(),
            environment: "production".to_string(),
            enrollment_revision: "1".to_string(),
            operation_id: "op".to_string(),
        }
    }

    #[test]
    fn runtime_accessors_explain_a_missing_service() {
        let state = AppState::new();
        assert_eq!(
            state.runtime().err().expect("no runtime"),
            "the Hub service is not available"
        );
        assert_eq!(
            state.hub().expect_err("no hub"),
            "the Hub service is not available"
        );
        assert!(state.identity().is_none());
        assert!(state.runtime_snapshot().is_err());
        assert!(state.diagnostics_endpoint().is_err());
        // Waking a missing supervisor is a no-op, never a panic.
        state.wake_supervisor();

        state.set_startup_error("the Hub service could not start: disk");
        assert_eq!(
            state.runtime().err().expect("startup error"),
            "the Hub service could not start: disk"
        );
        assert_eq!(state.service_settings().mode, "cloud");
        assert_eq!(
            state.service_settings().error.as_deref(),
            Some("the Hub service could not start: disk"),
            "windows must be able to explain a startup failure through service settings"
        );
        assert_eq!(state.sign_in_status().state, SignInState::Idle);
    }

    #[test]
    fn initialize_opens_the_hub_and_persists_private_state() {
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("Hub initialization");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.app.state::<AppState>();
        assert!(state.runtime().is_ok());
        assert!(state.hub().is_ok());
        assert!(dir.join("host").is_dir());
        assert!(dir.join("service.json").is_file());
        assert!(dir.join("installation-id").is_file());
        assert!(dir.join("host-identity-seed-v1").is_file());
        let settings = state.service_settings();
        assert_eq!(settings.mode, "cloud");
        assert_eq!(settings.cloud_environment, "production");
        assert!(settings.host_id.is_some());
        assert!(settings.host_name.is_some());
        assert!(settings.fingerprint.is_some());
        assert!(state.products().get("codex").is_some());
        assert_eq!(
            state.products().dsh().is_some(),
            dsh_bundle_available(&app.handle())
        );
        assert!(state.products().get("opencode").is_some());
        assert_eq!(
            state.products().opencode().is_some(),
            opencode_bundle_available(&app.handle())
        );
        let view = state.sign_in_status();
        assert!(
            matches!(view.state, SignInState::Idle | SignInState::Error),
            "{:?}",
            view.state
        );
        let snapshot = state.runtime_snapshot().expect("runtime snapshot");
        assert!(snapshot.schema_version > 0);
        assert_eq!(snapshot.build.name, "whalerein-hub");
        if let Some(endpoint) = state.diagnostics_endpoint().expect("diagnostics") {
            let address: std::net::SocketAddr = endpoint.parse().expect("socket address");
            assert!(address.ip().is_loopback());
        }
        tauri::async_runtime::block_on(state.shutdown_gracefully());
        assert!(state.runtime().is_err());
        // A second shutdown has nothing left to release.
        state.shutdown();
        tauri::async_runtime::block_on(state.shutdown_gracefully());
    }

    fn dsh_bundle_available(app: &tauri::AppHandle<tauri::test::MockRuntime>) -> bool {
        dsh_bundle_dir(app).is_some()
    }

    fn opencode_bundle_available(app: &tauri::AppHandle<tauri::test::MockRuntime>) -> bool {
        opencode_bundle_dir(app).is_some()
    }

    #[test]
    fn initialize_adopts_a_legacy_standalone_installation() {
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("installation-id"), b"legacy-installation\n").unwrap();
        {
            let hub = Hub::open(HubConfig::new(dir.join("host"))).unwrap();
            hub.set_authority(
                AuthorityId::standalone("legacy-installation").unwrap(),
                ServiceMode::Standalone,
            )
            .unwrap();
        }
        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("Hub initialization");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.app.state::<AppState>();
        assert_eq!(state.service_settings().mode, "standalone");
        assert_eq!(
            state.service_settings().host_id.as_deref(),
            Some("legacy-installation")
        );
        assert_eq!(state.sign_in_status().state, SignInState::Idle);
        tauri::async_runtime::block_on(state.shutdown_gracefully());
    }

    #[test]
    fn initialize_reports_a_lost_selection_without_switching_a_standalone_hub_to_cloud() {
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("installation-id"),
            b"lost-selection-installation\n",
        )
        .unwrap();
        std::fs::write(dir.join("host-identity-seed-v1"), [9u8; 32]).unwrap();
        {
            let hub = Hub::open(HubConfig::new(dir.join("host"))).unwrap();
            // The authority an enrolled self-hosted server persisted. It is
            // derived from the Access origin, so it differs from the
            // installation-id placeholder used while no server is bound.
            hub.set_authority(
                AuthorityId::standalone("lab-access-origin").unwrap(),
                ServiceMode::Standalone,
            )
            .unwrap();
        }

        // `service.json` is gone while the Hub's own durable state remains.
        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("Hub initialization");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.app.state::<AppState>();
        let settings = state.service_settings();
        assert!(settings
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("missing although this Hub has existing state"));
        assert_eq!(
            settings.mode, "standalone",
            "a lost service selection must report the loss instead of silently switching an enrolled Standalone Hub to Cloud"
        );
        assert_eq!(
            state.hub().unwrap().service_status().mode,
            Some(ServiceMode::Standalone)
        );
        assert_eq!(
            state
                .hub()
                .unwrap()
                .authority()
                .map(|binding| binding.authority),
            Some(AuthorityId::standalone("lab-access-origin").unwrap()),
            "the restored self-hosted authority binding must survive a lost selection"
        );
        assert_eq!(state.sign_in_status().state, SignInState::Idle);
        tauri::async_runtime::block_on(state.shutdown_gracefully());

        // A second launch must reach the same decision: overwriting the
        // persisted authority with the placeholder would degrade the next
        // start into the Cloud default again.
        let relaunched = MockApp::new();
        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&relaunched.handle()).expect("second Hub initialization");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");
        let state = relaunched.app.state::<AppState>();
        assert_eq!(
            state.service_settings().mode,
            "standalone",
            "the lost-selection Standalone mode must remain stable across restarts"
        );
        assert!(state
            .service_settings()
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("missing although this Hub has existing state"));
        tauri::async_runtime::block_on(state.shutdown_gracefully());
    }

    #[test]
    fn initialize_keeps_cloud_for_a_lost_selection_with_a_persisted_cloud_authority() {
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("installation-id"), b"lost-cloud-selection\n").unwrap();
        std::fs::write(dir.join("host-identity-seed-v1"), [9u8; 32]).unwrap();
        {
            let hub = Hub::open(HubConfig::new(dir.join("host"))).unwrap();
            hub.set_authority(
                AuthorityId::cloud("workspace-test", "local").unwrap(),
                ServiceMode::Cloud,
            )
            .unwrap();
        }

        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("Hub initialization");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.app.state::<AppState>();
        let settings = state.service_settings();
        assert!(settings
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("missing although this Hub has existing state"));
        assert_eq!(
            settings.mode, "cloud",
            "the default Cloud selection still applies when the persisted authority was Cloud"
        );
        tauri::async_runtime::block_on(state.shutdown_gracefully());
    }

    #[test]
    fn initialize_reports_a_corrupt_service_selection() {
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(service::SERVICE_FILE), b"{not json").unwrap();
        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("Hub initialization");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.app.state::<AppState>();
        assert_eq!(state.service_settings().mode, "cloud");
        assert!(state
            .service_settings()
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("service settings are invalid"));
        tauri::async_runtime::block_on(state.shutdown_gracefully());
    }

    #[test]
    fn route_generations_are_monotonic_and_persisted() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(next_route_generation(dir.path()).unwrap(), 1);
        assert_eq!(next_route_generation(dir.path()).unwrap(), 2);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("cloud-route-generation")).unwrap(),
            "2\n"
        );
        // A corrupt counter fails closed instead of silently lowering the
        // durable generation and leaving an older Access route installed.
        std::fs::write(dir.path().join("cloud-route-generation"), b"not-a-number").unwrap();
        assert!(
            next_route_generation(dir.path()).is_err(),
            "a corrupt route-generation counter must fail closed"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("cloud-route-generation")).unwrap(),
            "not-a-number",
            "the corrupt counter must not be overwritten"
        );
        // Restoring the last numeric value resumes the monotonic sequence.
        std::fs::write(dir.path().join("cloud-route-generation"), b"2\n").unwrap();
        assert_eq!(next_route_generation(dir.path()).unwrap(), 3);
        // A counter path that cannot be read as a numeric file also fails closed.
        let unreadable = tempfile::tempdir().unwrap();
        std::fs::create_dir(unreadable.path().join("cloud-route-generation")).unwrap();
        assert!(next_route_generation(unreadable.path()).is_err());
        // A file where the directory must be is reported.
        let blocked = tempfile::tempdir().unwrap();
        std::fs::write(blocked.path().join("state"), b"file").unwrap();
        assert!(next_route_generation(&blocked.path().join("state")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn route_generation_writes_replace_the_counter_atomically() {
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        assert_eq!(next_route_generation(dir.path()).unwrap(), 1);
        let path = dir.path().join("cloud-route-generation");
        let mut previous = std::fs::File::open(&path).unwrap();
        assert_eq!(next_route_generation(dir.path()).unwrap(), 2);
        let mut previous_contents = String::new();
        previous.read_to_string(&mut previous_contents).unwrap();
        assert_eq!(
            previous_contents, "1\n",
            "the previous generation file must stay intact until an atomic replacement"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "2\n");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "no temporary files may survive");
    }

    #[test]
    fn private_directories_and_files_report_io_failures() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, b"occupied").unwrap();
        assert!(create_private_directory(&file).is_err());
        assert!(write_private_file(&file.join("child"), b"value").is_err());
    }

    #[test]
    fn installation_ids_are_reused_and_created_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let first = installation_id(dir.path()).unwrap();
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(installation_id(dir.path()).unwrap(), first);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("installation-id")).unwrap(),
            format!("{first}\n")
        );
        // The atomic replacement leaves no temporary file behind.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temporary files: {leftovers:?}");

        std::fs::write(dir.path().join("installation-id"), b"  fixed-id  \n").unwrap();
        assert_eq!(installation_id(dir.path()).unwrap(), "fixed-id");
    }

    #[test]
    fn a_corrupt_installation_id_is_reported_and_preserved() {
        // The installation id scopes the OS Keychain account key and is the
        // Host id peers pair with. A file that exists but holds no usable id
        // (a crash during an in-place write could leave it empty, or the bytes
        // may be unreadable) is damage, not a fresh install: replacing it would
        // silently change the Host identity and strand the sign-in and pairings.
        for corrupt in [
            b"   \n".as_slice(),
            &[0xff, 0xfe, 0x00][..],
            b"\n".as_slice(),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("installation-id");
            std::fs::write(&path, corrupt).unwrap();
            let error = installation_id(dir.path())
                .expect_err("a damaged installation id must not regenerate silently")
                .to_string();
            assert!(error.contains("installation id"), "{error}");
            assert_eq!(
                std::fs::read(&path).unwrap(),
                corrupt,
                "the damaged file must be preserved so the owner can recover it"
            );
        }
    }

    #[test]
    fn initialize_reports_a_corrupt_installation_id_without_replacing_it() {
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        // A persisted Standalone selection must stay visible behind the error:
        // the damaged identity must not render the Cloud sign-in screen.
        service::save_config(
            &dir,
            &ServiceConfig {
                mode: Mode::Standalone,
                ..ServiceConfig::default()
            },
        )
        .unwrap();
        std::fs::write(dir.join("installation-id"), b"   \n").unwrap();
        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("startup stays alive to explain the damage");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.app.state::<AppState>();
        assert!(
            state.runtime().is_err(),
            "a damaged identity must not publish a Hub runtime"
        );
        let settings = state.service_settings();
        let error = settings
            .error
            .as_deref()
            .expect("startup error must reach ServiceSettings.error");
        assert!(error.contains("installation id"), "{error}");
        assert!(
            error.contains("installation-id") && error.contains("backup"),
            "the error must name the damaged file and explain recovery: {error}"
        );
        assert_eq!(
            settings.mode, "standalone",
            "the persisted mode must stay visible behind the startup error"
        );
        assert_eq!(
            std::fs::read(dir.join("installation-id")).unwrap(),
            b"   \n",
            "startup must not overwrite the damaged identity"
        );
        tauri::async_runtime::block_on(state.shutdown_gracefully());
    }

    #[test]
    fn initialize_surfaces_a_corrupt_host_identity_seed_instead_of_aborting_startup() {
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("installation-id"), b"seed-error-installation\n").unwrap();
        std::fs::write(dir.join("host-identity-seed-v1"), b"short").unwrap();
        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("startup stays alive to explain the damage");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.app.state::<AppState>();
        assert!(
            state.runtime().is_err(),
            "a damaged Host identity seed must not publish a Hub runtime"
        );
        let error = state
            .service_settings()
            .error
            .expect("startup error must reach ServiceSettings.error");
        assert!(
            error.contains("host-identity-seed-v1") && error.contains("backup"),
            "the error must name the damaged seed and explain recovery: {error}"
        );
        assert_eq!(
            std::fs::read(dir.join("host-identity-seed-v1")).unwrap(),
            b"short",
            "startup must not overwrite the damaged seed"
        );
        tauri::async_runtime::block_on(state.shutdown_gracefully());
    }

    #[test]
    fn initialize_surfaces_an_unusable_state_directory_without_aborting_startup() {
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::fs::write(&dir, b"occupied").unwrap();
        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("startup stays alive to explain the failure");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.app.state::<AppState>();
        assert!(state.runtime().is_err());
        let error = state
            .service_settings()
            .error
            .expect("startup error must reach ServiceSettings.error");
        assert!(
            error.contains("state directory could not be prepared"),
            "{error}"
        );
        tauri::async_runtime::block_on(state.shutdown_gracefully());
    }

    #[test]
    fn builtin_dsh_registration_degrades_without_a_resolvable_home() {
        let _guard = env_lock();
        let app = MockApp::new();
        let hub = Hub::open(HubConfig::new(app.state_dir().join("host"))).unwrap();
        hub.set_authority(
            AuthorityId::standalone("no-home-test").unwrap(),
            ServiceMode::Standalone,
        )
        .unwrap();
        // Clear every home the built-in products derive a profile home from, so
        // registration has to degrade instead of resolving a real directory.
        let homes = [
            "HOME",
            "USERPROFILE",
            "DSH_HOME",
            "XDG_CONFIG_HOME",
            "OPENCODE_HOME",
        ];
        let saved = homes.map(|name| (name, std::env::var_os(name)));
        for name in homes {
            std::env::set_var(name, "");
        }
        let builtins = register_builtin_adapters(&hub, &app.handle());
        for (name, value) in saved {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        assert!(builtins.dsh.is_none());
        assert!(builtins.opencode.is_none());
    }

    #[tokio::test]
    async fn the_cloud_monitor_refreshes_an_expired_signed_in_account() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", server.local_addr().unwrap());
        let responder = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let (mut stream, _) = server.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let body = "{}";
            let reply = format!(
                "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
        });

        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        state.set_service_runtime(ServiceRuntime {
            data_dir: app.state_dir(),
            installation_id: crate::test_support::INSTALLATION.to_string(),
            configured: ServiceConfig {
                mode: Mode::Cloud,
                ..ServiceConfig::default()
            },
            account: Some(crate::auth::expired_test_account("owner@example.test")),
            enrolled: true,
            ..ServiceRuntime::default()
        });
        let client = AccountClient::new(
            CloudEnvironment::Production,
            crate::test_support::INSTALLATION,
        )
        .with_api_origin(origin);
        let _ = state
            .sync_cloud_with_client(&|| {}, true, false, &client)
            .await;
        responder.await.unwrap();
        assert_eq!(state.sign_in_status().state, SignInState::Expired);
    }

    #[test]
    fn host_identities_are_generated_persisted_and_validated() {
        let dir = tempfile::tempdir().unwrap();
        let first = load_host_identity(dir.path()).unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("host-identity-seed-v1")).unwrap(),
            first.private_key().to_vec()
        );
        let second = load_host_identity(dir.path()).unwrap();
        assert_eq!(first.fingerprint(), second.fingerprint());

        std::fs::write(dir.path().join("host-identity-seed-v1"), b"short").unwrap();
        assert_eq!(
            load_host_identity(dir.path()).map(|_| ()).unwrap_err(),
            "stored Host identity seed has the wrong length"
        );
        std::fs::remove_file(dir.path().join("host-identity-seed-v1")).unwrap();
        std::fs::create_dir(dir.path().join("host-identity-seed-v1")).unwrap();
        assert_eq!(
            load_host_identity(dir.path()).map(|_| ()).unwrap_err(),
            "Host identity seed could not be read"
        );
    }

    #[test]
    fn dsh_bundle_resolution_prefers_a_packaged_or_overridden_checkout() {
        let _guard = env_lock();
        let app = MockApp::new();
        let handle = app.handle();
        let override_dir = tempfile::tempdir().unwrap();
        std::fs::write(override_dir.path().join("package.json"), b"{}").unwrap();
        std::env::set_var("WHALEREIN_DSH_BUNDLE", override_dir.path());
        assert_eq!(
            dsh_bundle_dir(&handle).as_deref(),
            Some(override_dir.path())
        );
        // A directory without the bundle manifest falls through to the
        // development checkout.
        let empty = tempfile::tempdir().unwrap();
        std::env::set_var("WHALEREIN_DSH_BUNDLE", empty.path());
        let development = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../host/plugins/dsh-app-server");
        assert_eq!(
            dsh_bundle_dir(&handle),
            development
                .join("package.json")
                .exists()
                .then_some(development)
        );
        std::env::remove_var("WHALEREIN_DSH_BUNDLE");
    }

    #[test]
    fn opencode_bundle_resolution_prefers_a_packaged_or_overridden_checkout() {
        let _guard = env_lock();
        let app = MockApp::new();
        let handle = app.handle();
        let override_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            override_dir.path().join(OPENCODE_BUNDLE_FILE),
            b"// whalerein-plugin version=0.1.0\n",
        )
        .unwrap();
        std::env::set_var("WHALEREIN_OPENCODE_BUNDLE", override_dir.path());
        assert_eq!(
            opencode_bundle_dir(&handle).as_deref(),
            Some(override_dir.path())
        );
        // A directory without the bundled plugin falls through to the
        // development build output.
        let empty = tempfile::tempdir().unwrap();
        std::env::set_var("WHALEREIN_OPENCODE_BUNDLE", empty.path());
        let development = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../host/plugins/opencode-app-server/dist");
        assert_eq!(
            opencode_bundle_dir(&handle),
            development
                .join(OPENCODE_BUNDLE_FILE)
                .exists()
                .then_some(development)
        );
        std::env::remove_var("WHALEREIN_OPENCODE_BUNDLE");
    }

    #[test]
    fn builtin_adapters_register_every_packaged_app_server_bundle() {
        // The bundle resolvers read process-global environment variables set by
        // the other resolution tests; without the same lock these assertions
        // flap.
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(dir.path().join("host"))).unwrap();
        let builtins = register_builtin_adapters(&hub, &app.handle());
        assert_eq!(
            builtins.dsh.is_some(),
            dsh_bundle_dir(&app.handle()).is_some()
        );
        assert_eq!(
            builtins.opencode.is_some(),
            opencode_bundle_dir(&app.handle()).is_some()
        );
    }

    #[test]
    fn builtin_adapters_register_both_app_server_products_from_overrides() {
        let _guard = env_lock();
        let app = MockApp::new();
        let dsh_bundle = tempfile::tempdir().unwrap();
        std::fs::write(dsh_bundle.path().join("package.json"), b"{}").unwrap();
        let opencode_bundle = tempfile::tempdir().unwrap();
        std::fs::write(
            opencode_bundle.path().join(OPENCODE_BUNDLE_FILE),
            b"// whalerein-plugin version=0.1.0\n",
        )
        .unwrap();
        std::env::set_var("WHALEREIN_DSH_BUNDLE", dsh_bundle.path());
        std::env::set_var("WHALEREIN_OPENCODE_BUNDLE", opencode_bundle.path());

        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(dir.path().join("host"))).unwrap();
        let builtins = register_builtin_adapters(&hub, &app.handle());

        std::env::remove_var("WHALEREIN_DSH_BUNDLE");
        std::env::remove_var("WHALEREIN_OPENCODE_BUNDLE");
        assert!(builtins.dsh.is_some(), "DSH adapter must register");
        assert!(
            builtins.opencode.is_some(),
            "OpenCode adapter must register next to DSH"
        );
    }

    #[test]
    fn dsh_bin_override_trims_and_ignores_blank_values() {
        let _guard = env_lock();
        std::env::remove_var("WHALEREIN_DSH_BIN");
        assert_eq!(dsh_bin_override(), None);
        std::env::set_var("WHALEREIN_DSH_BIN", "   ");
        assert_eq!(dsh_bin_override(), None);
        std::env::set_var("WHALEREIN_DSH_BIN", " /opt/custom/bin/dsh ");
        assert_eq!(dsh_bin_override().as_deref(), Some("/opt/custom/bin/dsh"));
        std::env::remove_var("WHALEREIN_DSH_BIN");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn initialize_reports_an_unreadable_keychain_session() {
        if std::env::var_os("WHALEREIN_KEYCHAIN_TESTS").is_none() {
            eprintln!(
                "keychain test skipped: set WHALEREIN_KEYCHAIN_TESTS=1 in an unlocked session"
            );
            return;
        }
        let _keychain = keychain_lock();
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("installation-id"),
            format!("corrupt-installation-{}\n", std::process::id()).as_bytes(),
        )
        .unwrap();
        let store = whalerein_cloud_account::secrets::KeyringSecretStore::new(
            crate::build_info::keyring_service(),
        );
        let key = format!(
            "account:production:corrupt-installation-{}",
            std::process::id()
        );
        whalerein_cloud_account::secrets::SecretStore::save(&store, &key, b"not-json").unwrap();

        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("Hub initialization");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.app.state::<AppState>();
        assert_eq!(state.sign_in_status().state, SignInState::Error);
        assert!(state.sign_in_status().error.is_some());
        assert!(state.service_settings().account_email.is_none());
        whalerein_cloud_account::secrets::SecretStore::delete(&store, &key).unwrap();
        tauri::async_runtime::block_on(state.shutdown_gracefully());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn initialize_restores_a_keychain_account() {
        if std::env::var_os("WHALEREIN_KEYCHAIN_TESTS").is_none() {
            eprintln!(
                "keychain test skipped: set WHALEREIN_KEYCHAIN_TESTS=1 in an unlocked session"
            );
            return;
        }
        let _keychain = keychain_lock();
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("installation-id"),
            format!("keychain-installation-{}\n", std::process::id()).as_bytes(),
        )
        .unwrap();
        let client = AccountClient::new(
            CloudEnvironment::Production,
            &format!("keychain-installation-{}", std::process::id()),
        );
        let _ = client.clear();
        client
            .save(&crate::auth::test_account("restored@example.test"))
            .expect("seed keychain");

        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("Hub initialization");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.app.state::<AppState>();
        assert_eq!(state.sign_in_status().state, SignInState::SignedIn);
        assert_eq!(
            state.service_settings().account_email.as_deref(),
            Some("restored@example.test")
        );
        tauri::async_runtime::block_on(state.shutdown_gracefully());
        client.clear().expect("clear keychain");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn initialize_discards_an_expired_keychain_session() {
        if std::env::var_os("WHALEREIN_KEYCHAIN_TESTS").is_none() {
            eprintln!(
                "keychain test skipped: set WHALEREIN_KEYCHAIN_TESTS=1 in an unlocked session"
            );
            return;
        }
        let _keychain = keychain_lock();
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("installation-id"),
            format!("expired-installation-{}\n", std::process::id()).as_bytes(),
        )
        .unwrap();
        let client = AccountClient::new(
            CloudEnvironment::Production,
            &format!("expired-installation-{}", std::process::id()),
        );
        let _ = client.clear();
        client
            .save(&crate::auth::expired_test_account("expired@example.test"))
            .expect("seed expired keychain session");

        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("Hub initialization");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.app.state::<AppState>();
        assert_eq!(state.sign_in_status().state, SignInState::Expired);
        assert!(state.sign_in_status().error.is_some());
        assert!(state.service_settings().account_email.is_none());
        assert!(client.load().expect("keychain cleared").is_none());
        tauri::async_runtime::block_on(state.shutdown_gracefully());
    }

    #[test]
    fn initialize_reuses_an_existing_selection() {
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        service::save_config(
            &dir,
            &ServiceConfig {
                mode: Mode::Standalone,
                legacy_standalone_relay: Some("relay.example:8443".to_string()),
                ..ServiceConfig::default()
            },
        )
        .unwrap();
        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("Hub initialization");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.app.state::<AppState>();
        let settings = state.service_settings();
        assert_eq!(settings.mode, "standalone");
        assert_eq!(
            settings.standalone_relay.as_deref(),
            Some("relay.example:8443")
        );
        assert!(settings.legacy_standalone_relay);
        assert_eq!(settings.standalone, None);
        tauri::async_runtime::block_on(state.shutdown_gracefully());
    }

    #[test]
    fn initialize_reports_a_hub_that_cannot_open() {
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        // A file where the Hub's state directory must be.
        std::fs::write(dir.join("host"), b"occupied").unwrap();
        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("initialization reports the failure");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.app.state::<AppState>();
        assert!(state
            .runtime()
            .err()
            .expect("no runtime")
            .starts_with("the Hub service could not start:"));
        assert!(
            state
                .service_settings()
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with("the Hub service could not start:")),
            "the startup failure must reach the Settings/Advanced error surface"
        );
        assert!(state.hub().is_err());
    }

    #[test]
    fn installation_id_reports_an_unwritable_state_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("installation-id")).unwrap();
        assert!(installation_id(dir.path()).is_err());
    }

    #[tokio::test]
    async fn the_cloud_monitor_skips_a_busy_service_transition() {
        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        let busy = state.service_ops.lock().await;
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            monitor_cloud(app.handle()),
        )
        .await;
        assert!(
            result.is_err(),
            "the monitor keeps waiting for its next turn"
        );
        drop(busy);
        assert_eq!(state.sign_in_status().state, SignInState::Idle);
    }

    #[tokio::test]
    async fn the_cloud_monitor_observes_the_runtime_until_cancelled() {
        let (app, _runtime) = standalone_app().await;
        let handle = app.handle();
        let state = app.state();
        state.set_sign_in_view(SignInView::new(SignInState::Idle), 1);
        // The monitor loop never exits on its own; one bounded turn proves it
        // reads the managed state and waits for a wake-up without panicking.
        let result =
            tokio::time::timeout(std::time::Duration::from_millis(100), monitor_cloud(handle))
                .await;
        assert!(result.is_err(), "the monitor loop keeps running");
        assert_eq!(state.sign_in_status().state, SignInState::Idle);
    }

    #[tokio::test]
    async fn cloud_sign_in_requires_a_signed_out_cloud_hub() {
        let state = AppState::new();
        let app = MockApp::new();
        assert_eq!(
            state
                .begin_cloud_sign_in(app.handle(), false)
                .await
                .unwrap_err(),
            "the Hub service is not available"
        );

        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        assert_eq!(
            state
                .begin_cloud_sign_in(app.handle(), false)
                .await
                .unwrap_err(),
            "Sign-in requires a signed-out Cloud Hub."
        );

        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        state.set_sign_in_view(SignInView::new(SignInState::Waiting), 7);
        // An attempt that is already waiting is not restarted.
        state
            .begin_cloud_sign_in(app.handle(), false)
            .await
            .unwrap();
        assert_eq!(state.sign_in_status().state, SignInState::Waiting);
    }

    #[tokio::test]
    async fn sign_out_requires_cloud_and_clears_local_state() {
        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        assert_eq!(
            state.sign_out_cloud(app.handle()).await.unwrap_err(),
            "The Hub is not using Cloud."
        );

        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        let signed_out = state.sign_out_cloud_with(&|| {}).await;
        assert_eq!(signed_out, Ok(true), "{signed_out:?}");
        assert_eq!(state.sign_in_status().state, SignInState::Idle);
        assert!(state.service_settings().account_email.is_none());
    }

    #[tokio::test]
    async fn sign_out_skips_remote_disable_when_hub_was_never_enrolled() {
        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        state.set_service_runtime(ServiceRuntime {
            data_dir: app.state_dir(),
            installation_id: crate::test_support::INSTALLATION.to_string(),
            configured: ServiceConfig {
                mode: Mode::Cloud,
                environment: CloudEnvironment::Local,
                ..ServiceConfig::default()
            },
            account: Some(crate::auth::test_account("owner@example.test")),
            enrolled: false,
            error: Some("Could not connect this Hub to Cloud. Retrying automatically.".into()),
            ..ServiceRuntime::default()
        });
        // Local environment has no CA/server running here; if sign-out tried to
        // call `/api/hosts/{id}/disable` it would fail and return `Ok(false)`.
        let signed_out = state.sign_out_cloud_with(&|| {}).await;
        assert_eq!(
            signed_out,
            Ok(true),
            "signing out an unenrolled Hub should skip remote disable: {signed_out:?}"
        );
        assert!(state.service().account.is_none());
        assert!(state.service_settings().error.is_none());
    }

    /// Process-local credential store whose deletion can be refused, to drive
    /// the OS Keychain refusal path of sign-out without touching the real one.
    struct KeychainRefusalStore {
        inner: whalerein_cloud_account::secrets::MemorySecretStore,
        refuse_delete: std::sync::atomic::AtomicBool,
    }

    impl KeychainRefusalStore {
        fn new() -> Self {
            Self {
                inner: whalerein_cloud_account::secrets::MemorySecretStore::new(),
                refuse_delete: std::sync::atomic::AtomicBool::new(false),
            }
        }

        fn refuse_delete(&self, refuse: bool) {
            self.refuse_delete
                .store(refuse, std::sync::atomic::Ordering::Release);
        }
    }

    impl whalerein_cloud_account::secrets::SecretStore for KeychainRefusalStore {
        fn load(
            &self,
            key: &str,
        ) -> Result<Option<Vec<u8>>, whalerein_cloud_account::secrets::SecretError> {
            self.inner.load(key)
        }

        fn save(
            &self,
            key: &str,
            value: &[u8],
        ) -> Result<(), whalerein_cloud_account::secrets::SecretError> {
            self.inner.save(key, value)
        }

        fn delete(&self, key: &str) -> Result<(), whalerein_cloud_account::secrets::SecretError> {
            if self
                .refuse_delete
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return Err(whalerein_cloud_account::secrets::SecretError::Unavailable);
            }
            self.inner.delete(key)
        }
    }

    #[tokio::test]
    async fn a_refused_keychain_deletion_keeps_the_cloud_account_signed_in() {
        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        state.set_service_runtime(ServiceRuntime {
            data_dir: app.state_dir(),
            installation_id: crate::test_support::INSTALLATION.to_string(),
            configured: ServiceConfig {
                mode: Mode::Cloud,
                ..ServiceConfig::default()
            },
            account: Some(crate::auth::test_account("owner@example.test")),
            enrolled: false,
            ..ServiceRuntime::default()
        });
        state.set_sign_in_view(SignInView::new(SignInState::SignedIn), 1);
        let store = Arc::new(KeychainRefusalStore::new());
        let client = AccountClient::new(
            CloudEnvironment::Production,
            crate::test_support::INSTALLATION,
        )
        // A closed loopback port keeps the best-effort session revoke
        // off the real Account Service.
        .with_api_origin("http://127.0.0.1:1".to_string())
        .with_secret_store(store.clone());
        client
            .save(&crate::auth::test_account("owner@example.test"))
            .expect("seed stored session");
        let selection = state.selection().expect("service selection");

        store.refuse_delete(true);
        let failed = state
            .sign_out_cloud_with_client(&|| {}, &selection, &client)
            .await;
        assert!(
            failed
                .as_ref()
                .is_err_and(|error| error.contains("Keychain")),
            "sign-out must report the refused deletion: {failed:?}"
        );
        // The owner was not signed out: the account stays visible and the
        // session stays in the credential store, so the next launch restores
        // the same signed-in state instead of contradicting the screen.
        assert_eq!(
            state.service_settings().account_email.as_deref(),
            Some("owner@example.test"),
            "a failed credential deletion must not clear the in-memory account"
        );
        assert_eq!(state.sign_in_status().state, SignInState::SignedIn);
        assert!(
            client.load().expect("stored session").is_some(),
            "the still-valid session remains in the credential store"
        );

        // Unlocking the Keychain and retrying completes the sign-out.
        store.refuse_delete(false);
        assert_eq!(
            state
                .sign_out_cloud_with_client(&|| {}, &selection, &client)
                .await,
            Ok(true)
        );
        assert!(state.service_settings().account_email.is_none());
        assert_eq!(state.sign_in_status().state, SignInState::Idle);
        assert!(client.load().expect("stored session").is_none());
    }

    #[tokio::test]
    async fn a_late_cloud_sync_does_not_apply_an_error_after_sign_out() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

                let (mut stream, _) = listener.accept().await.unwrap();
                let mut reader = tokio::io::BufReader::new(&mut stream);
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                drop(reader);
                entered.notify_one();
                release.notified().await;
                stream
                    .write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
            })
        };
        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        state.set_service_runtime(ServiceRuntime {
            data_dir: app.state_dir(),
            installation_id: crate::test_support::INSTALLATION.to_string(),
            configured: ServiceConfig {
                mode: Mode::Cloud,
                ..ServiceConfig::default()
            },
            account: Some(crate::auth::test_account("owner@example.test")),
            ..ServiceRuntime::default()
        });
        let client = crate::auth::AccountClient::new(
            CloudEnvironment::Production,
            crate::test_support::INSTALLATION,
        )
        .with_api_origin(origin);
        let app_state: &AppState = &state;
        let sync = app_state.sync_cloud_with_client(&|| {}, false, false, &client);
        let clear = async {
            entered.notified().await;
            app_state.service().account = None;
            app_state.service().enrolled = false;
            app_state.service().error = None;
            app_state.sign_in().view = SignInView::default();
            release.notify_one();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(sync, clear)
        })
        .await
        .expect("account revalidation did not finish");
        server.await.unwrap();

        assert_eq!(
            result,
            Ok(()),
            "a stale sync failure must not be returned after sign-out"
        );
        assert!(
            state.service_settings().error.is_none(),
            "a stale sync failure must not be shown after sign-out"
        );
        assert!(state.service().account.is_none());
    }

    /// A completed browser sign-in must apply the account and run the
    /// post-login sync under one service-operation guard, then return.
    ///
    /// The #27 follow-up re-acquired that same guard before the sync. That
    /// deadlocks `finish_login` forever (Tokio mutexes are not reentrant), so
    /// this test fails by timeout when the second acquisition comes back.
    #[tokio::test]
    async fn login_completion_runs_the_sync_under_one_service_operation_guard() {
        let app = MockApp::new();
        // No Hub runtime: `sync_cloud` fails fast on the missing service, so the
        // test needs neither a Hub nor a network server to finish the sync.
        app.configure(Mode::Cloud, None);
        let state = app.state();
        state.set_sign_in_view(SignInView::new(SignInState::Waiting), 7);
        let client = AccountClient::new(
            CloudEnvironment::Production,
            crate::test_support::INSTALLATION,
        )
        .with_secret_store(std::sync::Arc::new(
            whalerein_cloud_account::secrets::MemorySecretStore::new(),
        ));
        let handle = app.handle();

        let completed = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            finish_login(
                &handle,
                state.inner(),
                &client,
                7,
                false,
                Ok(crate::auth::test_account("owner@example.test")),
            ),
        )
        .await;

        assert!(
            completed.is_ok(),
            "finish_login did not return: the service-operation guard was re-acquired"
        );
        assert_eq!(state.sign_in_status().state, SignInState::SignedIn);
        assert_eq!(
            state.service_settings().account_email.as_deref(),
            Some("owner@example.test")
        );
        assert!(
            state.service_ops.try_lock().is_ok(),
            "finish_login returned while still holding the service-operation guard"
        );
    }

    #[tokio::test]
    async fn switching_modes_persists_and_reconfigures_the_runtime() {
        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        assert_eq!(
            state
                .switch_service_mode(app.handle(), "hybrid", "production")
                .await
                .unwrap_err(),
            "unknown service mode: hybrid"
        );
        assert_eq!(
            state
                .switch_service_mode(app.handle(), "standalone", "qa")
                .await
                .unwrap_err(),
            "unknown Cloud environment: qa"
        );
        // An unchanged selection short-circuits.
        let unchanged = state
            .switch_service_mode(app.handle(), "standalone", "production")
            .await
            .unwrap();
        assert_eq!(unchanged.mode, "standalone");
        let cloud = state
            .switch_service_mode(app.handle(), "cloud", "production")
            .await
            .unwrap();
        assert_eq!(cloud.mode, "cloud");
        assert_eq!(cloud.cloud_environment, "production");
        let persisted = service::load_config(&app.state_dir()).unwrap().unwrap();
        assert_eq!(persisted.mode, Mode::Cloud);
        let standalone = state
            .switch_service_mode(app.handle(), "standalone", "production")
            .await
            .unwrap();
        assert_eq!(standalone.mode, "standalone");
    }

    #[tokio::test]
    async fn switching_to_cloud_restores_the_local_host_name() {
        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        crate::test_support::connect_profile(
            &app,
            crate::test_support::standalone_profile("ws://127.0.0.1:1/v1/ws"),
        )
        .await
        .expect("standalone enrollment");
        assert_eq!(
            state.service_settings().host_name.as_deref(),
            Some("Test Hub")
        );

        state
            .switch_service_mode(app.handle(), "cloud", "production")
            .await
            .unwrap();

        let settings = state.service_settings();
        assert_eq!(settings.mode, "cloud");
        assert_eq!(settings.standalone, None);
        // The dormant self-hosted profile keeps the server-issued name, but the
        // owner-facing status of a Cloud Hub must name this machine again.
        assert_eq!(
            settings.host_name,
            Some(service::host_name()),
            "a Cloud Hub must not keep the dormant self-hosted server's display name"
        );
        let persisted = service::load_config(&app.state_dir()).unwrap().unwrap();
        assert_eq!(persisted.mode, Mode::Cloud);
        assert!(
            persisted.standalone.is_some(),
            "the dormant enrollment must survive the mode switch"
        );
    }

    #[tokio::test]
    async fn the_deprecated_relay_command_is_refused_with_re_enrollment_guidance() {
        let error =
            crate::commands::set_standalone_relay("relay.example:8443".to_string()).unwrap_err();
        assert_eq!(error.code, "unsupported");
        assert!(error.message.contains("Re-enroll this Hub"));
        assert!(!error.message.contains("WHALEREIN_HUB_ACCESS"));
    }

    #[tokio::test]
    async fn standalone_management_commands_require_a_standalone_selection() {
        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        assert_eq!(
            state
                .update_standalone_display_name(app.handle(), "Lab Mac")
                .await
                .unwrap_err(),
            "Switch to Standalone before renaming a self-hosted server."
        );
        assert_eq!(
            state
                .disconnect_standalone_server(app.handle())
                .await
                .unwrap_err(),
            "Switch to Standalone before disconnecting a self-hosted server."
        );
        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        assert!(state
            .update_standalone_display_name(app.handle(), "Lab Mac")
            .await
            .unwrap_err()
            .contains("No self-hosted server"));
    }

    #[tokio::test]
    async fn enrolling_persists_the_profile_and_manages_its_name_and_disconnect() {
        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        crate::test_support::connect_profile(
            &app,
            crate::test_support::standalone_profile("ws://127.0.0.1:1/v1/ws"),
        )
        .await
        .expect("standalone enrollment");

        let settings = state.service_settings();
        assert_eq!(settings.mode, "standalone");
        let server = settings.standalone.clone().expect("projected server");
        assert_eq!(server.access_origin, "http://127.0.0.1:1");
        assert_eq!(server.display_name, "Test Hub");
        assert_eq!(server.host_id, crate::test_support::INSTALLATION);
        assert!(!server.ca_configured);
        assert!(!settings.legacy_standalone_relay);
        assert_eq!(settings.standalone_relay, None);
        assert_eq!(settings.host_name.as_deref(), Some("Test Hub"));
        assert_eq!(
            settings.host_id.as_deref(),
            Some(crate::test_support::INSTALLATION)
        );
        let persisted = service::load_config(&app.state_dir()).unwrap().unwrap();
        assert_eq!(persisted.mode, Mode::Standalone);
        assert!(persisted.standalone.is_some());

        // Rename normalizes and persists; the projected name follows.
        state
            .update_standalone_display_name(app.handle(), "  Lab   Mac ")
            .await
            .unwrap();
        assert_eq!(
            state
                .service_settings()
                .standalone
                .as_ref()
                .map(|server| server.display_name.as_str()),
            Some("Lab Mac")
        );
        assert_eq!(
            state.service_settings().host_name.as_deref(),
            Some("Lab Mac")
        );
        assert!(state
            .update_standalone_display_name(app.handle(), "   ")
            .await
            .is_err());

        // Disconnect stops the relay and leaves Standalone selected but empty.
        state
            .disconnect_standalone_server(app.handle())
            .await
            .unwrap();
        let settings = state.service_settings();
        assert_eq!(settings.mode, "standalone");
        assert_eq!(settings.standalone, None);
        assert_eq!(
            settings.host_id.as_deref(),
            Some(crate::test_support::INSTALLATION)
        );
        assert!(service::load_config(&app.state_dir())
            .unwrap()
            .unwrap()
            .standalone
            .is_none());
        // An un-enrolled Standalone Hub has no server-issued name: the status
        // bar must fall back to this machine, not keep the disconnected
        // server's old display name.
        assert_eq!(settings.host_name, Some(service::host_name()));
    }

    #[tokio::test]
    async fn disconnecting_never_removes_a_ca_file_outside_the_state_directory() {
        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        let outside = tempfile::NamedTempFile::new().unwrap();
        let mut profile = crate::test_support::local_profile();
        profile.ca_pem_path = Some(outside.path().to_path_buf());
        {
            let mut service = state.service();
            service.configured.mode = Mode::Standalone;
            service.configured.standalone = Some(profile);
        }
        state
            .disconnect_standalone_server(app.handle())
            .await
            .unwrap();
        assert!(
            outside.path().exists(),
            "a CA path outside the state directory must never be deleted"
        );
        assert!(state.service_settings().standalone.is_none());
    }

    #[tokio::test]
    async fn a_server_rebind_invalidates_a_pending_pairing_invitation() {
        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        crate::test_support::connect_profile(&app, crate::test_support::local_profile())
            .await
            .unwrap();
        *state
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(PendingPairing {
            expires_at_unix_ms: whalerein_hub::util::now_unix_ms() + 60_000,
            paired: None,
        });
        assert_eq!(
            crate::commands::pairing_status(state.clone()).state,
            "waiting"
        );

        crate::test_support::connect_profile(
            &app,
            crate::test_support::standalone_profile("wss://relay.example.test/v1/ws"),
        )
        .await
        .unwrap();
        assert_eq!(
            crate::commands::pairing_status(state.clone()).state,
            "idle",
            "changing the server must invalidate the previous invitation"
        );
    }

    #[tokio::test]
    async fn retry_without_an_account_is_a_no_op() {
        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        state.retry_cloud(app.handle()).await.unwrap();
        assert_eq!(state.sign_in_status().state, SignInState::Idle);
        assert!(state.service_settings().error.is_none());
    }

    #[tokio::test]
    async fn expired_sessions_clear_credentials_and_require_a_new_sign_in() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", server.local_addr().unwrap());
        let responder = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let (mut stream, _) = server.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let body = "{}";
            let reply = format!(
                "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
        });

        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        state.set_service_runtime(ServiceRuntime {
            data_dir: app.state_dir(),
            installation_id: crate::test_support::INSTALLATION.to_string(),
            configured: ServiceConfig {
                mode: Mode::Cloud,
                ..ServiceConfig::default()
            },
            account: Some(crate::auth::expired_test_account("owner@example.test")),
            ..ServiceRuntime::default()
        });
        *state
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(PendingPairing {
            expires_at_unix_ms: whalerein_hub::util::now_unix_ms() + 60_000,
            paired: None,
        });
        let client = AccountClient::new(
            CloudEnvironment::Production,
            crate::test_support::INSTALLATION,
        )
        .with_api_origin(origin);
        state
            .sync_cloud_with_client(&|| {}, true, true, &client)
            .await
            .unwrap();
        responder.await.unwrap();
        let view = state.sign_in_status();
        assert_eq!(view.state, SignInState::Expired);
        assert!(view.error.is_some());
        assert!(state.service_settings().account_email.is_none());
        assert!(!state.service_settings().enrolled);
        assert_eq!(
            crate::commands::pairing_status(state.clone()).state,
            "idle",
            "an expired session must clear the pending pairing invitation"
        );
    }

    #[test]
    fn shutdown_takes_the_runtime_exactly_once() {
        let app = MockApp::new();
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(dir.path().join("host"))).unwrap();
        hub.set_authority(
            AuthorityId::standalone("test-installation").unwrap(),
            ServiceMode::Standalone,
        )
        .unwrap();
        let runtime = tauri::async_runtime::block_on(Runtime::start_async(
            hub,
            Arc::new(HostIdentity::generate()),
            None,
            "test-installation",
            None,
            ServiceSelection::standalone(),
        ));
        let state = app.state();
        state.set_runtime(runtime);
        assert!(state.runtime().is_ok());
        state.shutdown();
        assert!(state.runtime().is_err());
        state.shutdown();
    }

    #[tokio::test]
    async fn cloud_repair_reuses_a_cached_credential_after_revalidation() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut reader = tokio::io::BufReader::new(&mut stream);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).await.unwrap();
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let session = serde_json::to_value(crate::auth::test_account("owner@example.test"))
                .unwrap()["session"]
                .clone()
                .to_string();
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{session}",
                        session.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            request_line
        });

        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        service::save_credential(
            &app.state_dir(),
            CloudEnvironment::Production,
            &whalerein_hub::cloud::RelayCredential {
                ws_url: "ws://127.0.0.1:1".to_string(),
                username: "host".to_string(),
                password: "fixture".to_string(),
                node_id: "node".to_string(),
                incarnation: "1".to_string(),
                authority_public_key: "A".repeat(43),
                access_origin: "https://access.example".to_string(),
                issuer: "https://cloud.example".to_string(),
                workspace_id: "workspace-test".to_string(),
                region: "test".to_string(),
                service: "official-production".to_string(),
                environment: "production".to_string(),
                enrollment_revision: "1".to_string(),
                operation_id: "op".to_string(),
            },
        )
        .unwrap();
        state.set_service_runtime(ServiceRuntime {
            data_dir: app.state_dir(),
            installation_id: crate::test_support::INSTALLATION.to_string(),
            configured: ServiceConfig {
                mode: Mode::Cloud,
                ..ServiceConfig::default()
            },
            account: Some(crate::auth::test_account("owner@example.test")),
            enrolled: false,
            ..ServiceRuntime::default()
        });
        let client = AccountClient::new(
            CloudEnvironment::Production,
            crate::test_support::INSTALLATION,
        )
        .with_api_origin(origin)
        .with_secret_store(std::sync::Arc::new(
            whalerein_cloud_account::secrets::MemorySecretStore::new(),
        ));
        let result = state
            .sync_cloud_with_client(&|| {}, false, true, &client)
            .await;
        assert_eq!(result, Ok(()), "cached credential repair");
        assert!(state.service_settings().enrolled);
        assert!(state.service_settings().error.is_none());
        assert!(server.await.unwrap().starts_with("GET /api/v1/client/me "));
    }

    #[tokio::test]
    async fn cloud_repair_surfaces_enrollment_setup_errors() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut reader = tokio::io::BufReader::new(&mut stream);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).await.unwrap();
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let session = serde_json::to_value(crate::auth::test_account("owner@example.test"))
                .unwrap()["session"]
                .clone()
                .to_string();
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{session}",
                        session.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            request_line
        });

        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        state.set_service_runtime(ServiceRuntime {
            data_dir: app.state_dir(),
            // A corrupted installation id cannot be enrolled; the repair must
            // explain the setup failure instead of only showing "Relay offline".
            installation_id: "invalid/host-id".to_string(),
            configured: ServiceConfig {
                mode: Mode::Cloud,
                ..ServiceConfig::default()
            },
            account: Some(crate::auth::test_account("owner@example.test")),
            enrolled: false,
            ..ServiceRuntime::default()
        });
        let client = AccountClient::new(CloudEnvironment::Production, "invalid/host-id")
            .with_api_origin(origin)
            .with_secret_store(std::sync::Arc::new(
                whalerein_cloud_account::secrets::MemorySecretStore::new(),
            ));
        let result = state
            .sync_cloud_with_client(&|| {}, false, true, &client)
            .await;
        assert!(
            result
                .as_ref()
                .is_err_and(|error| error.contains("Host id is invalid")),
            "enrollment setup failure: {result:?}"
        );
        assert_eq!(
            state.service_settings().error.as_deref(),
            Some("Host id is invalid"),
            "the repair failure must reach the Settings error surface"
        );
        assert!(!state.service_settings().enrolled);
        assert!(server.await.unwrap().starts_with("GET /api/v1/client/me "));
    }

    #[test]
    fn enrollment_error_message_explains_structured_rejections() {
        assert!(enrollment_error_message(&CloudError::EnrollmentRejected(
            EnrollmentRejection::HostQuotaExceeded
        ))
        .contains("Host limit reached"));
        assert!(enrollment_error_message(&CloudError::EnrollmentRejected(
            EnrollmentRejection::EnrollmentPaused
        ))
        .contains("paused"));
        assert!(enrollment_error_message(&CloudError::EnrollmentRejected(
            EnrollmentRejection::HostAlreadyBound
        ))
        .contains("another workspace"));
        assert!(enrollment_error_message(&CloudError::EnrollmentRejected(
            EnrollmentRejection::RemovalPending
        ))
        .contains("being removed"));
        assert!(enrollment_error_message(&CloudError::EnrollmentRejected(
            EnrollmentRejection::ReauthenticationRequired
        ))
        .contains("Sign out and sign in again"));
        assert_eq!(
            enrollment_error_message(&CloudError::Network),
            "Could not connect this Hub to Cloud. Retrying automatically."
        );
    }

    #[tokio::test]
    async fn a_successful_periodic_refresh_clears_a_transient_cloud_error() {
        let (origin, server) =
            serve_me_sequence(vec![(503, "{}".to_string()), (200, session_body(None))]).await;
        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        state.set_service_runtime(ServiceRuntime {
            data_dir: app.state_dir(),
            installation_id: crate::test_support::INSTALLATION.to_string(),
            configured: ServiceConfig {
                mode: Mode::Cloud,
                ..ServiceConfig::default()
            },
            account: Some(crate::auth::test_account("owner@example.test")),
            enrolled: true,
            ..ServiceRuntime::default()
        });
        let client = memory_account_client(origin);
        let unavailable = "Could not reach WhaleRein Cloud. Check your connection and try again.";

        let failed = state
            .sync_cloud_with_client(&|| {}, true, true, &client)
            .await;
        assert_eq!(
            failed,
            Err(unavailable.to_string()),
            "a forced retry during an outage reports the transient Cloud failure"
        );
        assert_eq!(state.service_settings().error.as_deref(), Some(unavailable));

        let recovered = state
            .sync_cloud_with_client(&|| {}, true, false, &client)
            .await;
        assert_eq!(recovered, Ok(()));
        assert_eq!(
            state.service_settings().error,
            None,
            "a successful authenticated periodic refresh is recovery and must clear the transient Cloud error"
        );
        server.await.unwrap();
    }

    #[test]
    fn corrupt_settings_error_survives_a_successful_cloud_sync_until_a_valid_save() {
        let _guard = env_lock();
        let (origin, server) =
            tauri::async_runtime::block_on(serve_me_sequence(vec![(200, session_body(None))]));
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(service::SERVICE_FILE), b"{not json").unwrap();
        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        // `initialize` starts the runtime through Tauri's synchronous startup
        // path, so it runs outside a Tokio test runtime.
        initialize(&app.handle()).expect("Hub initialization");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");
        let state = app.app.state::<AppState>();
        tauri::async_runtime::block_on(async {
            // Keep the spawned monitor out of this direct sync; its first turn
            // cannot race the account installed below.
            let monitor_guard = state.service_ops.lock().await;
            let damaged = state
                .service_settings()
                .error
                .expect("corrupt settings are reported at startup");
            assert!(
                damaged.contains("service settings are invalid"),
                "{damaged}"
            );
            state.service().account = Some(crate::auth::test_account("owner@example.test"));
            service::save_credential(
                &dir,
                CloudEnvironment::Production,
                &cached_relay_credential(),
            )
            .unwrap();
            let client = memory_account_client(origin);

            let synced = state
                .sync_cloud_with_client(&|| {}, true, false, &client)
                .await;
            assert_eq!(
                synced,
                Ok(()),
                "the restorable account should repair the Cloud relay"
            );
            assert!(state.service_settings().enrolled);
            assert_eq!(
                state.service_settings().error.as_deref(),
                Some(damaged.as_str()),
                "a successful sync must not hide that service.json is still corrupt"
            );
            {
                let service = state.service();
                assert_eq!(service.config_error.as_deref(), Some(damaged.as_str()));
                assert_eq!(
                    service.error, None,
                    "the successful sync owns only the transient slot"
                );
            }
            assert_eq!(
                std::fs::read(dir.join(service::SERVICE_FILE)).unwrap(),
                b"{not json"
            );
            assert!(service::load_config(&dir).is_err());

            // Stop the monitor before releasing the guard so no background
            // refresh touches the fake Account Service while the repair save
            // runs.
            state.shutdown_gracefully().await;
            server.await.unwrap();
            drop(monitor_guard);
        });

        // A valid save repairs the file and is the point where the durable
        // warning may clear.
        assert!(tauri::async_runtime::block_on(state.set_prevent_sleep(true)).unwrap());
        assert_eq!(
            state.service_settings().error,
            None,
            "a valid save repairs the durable configuration error"
        );
        let repaired = service::load_config(&dir)
            .unwrap()
            .expect("valid service.json");
        assert!(repaired.prevent_sleep);
    }

    /// Process-local credential store whose save can be refused once, to drive
    /// the Keychain write failure path without touching the real one.
    struct SaveRefusalStore {
        inner: whalerein_cloud_account::secrets::MemorySecretStore,
        refuse_save: std::sync::atomic::AtomicBool,
    }

    impl SaveRefusalStore {
        fn new() -> Self {
            Self {
                inner: whalerein_cloud_account::secrets::MemorySecretStore::new(),
                refuse_save: std::sync::atomic::AtomicBool::new(false),
            }
        }

        fn refuse_save(&self, refuse: bool) {
            self.refuse_save
                .store(refuse, std::sync::atomic::Ordering::Release);
        }
    }

    impl whalerein_cloud_account::secrets::SecretStore for SaveRefusalStore {
        fn load(
            &self,
            key: &str,
        ) -> Result<Option<Vec<u8>>, whalerein_cloud_account::secrets::SecretError> {
            self.inner.load(key)
        }

        fn save(
            &self,
            key: &str,
            value: &[u8],
        ) -> Result<(), whalerein_cloud_account::secrets::SecretError> {
            if self.refuse_save.load(std::sync::atomic::Ordering::Acquire) {
                return Err(whalerein_cloud_account::secrets::SecretError::Unavailable);
            }
            self.inner.save(key, value)
        }

        fn delete(&self, key: &str) -> Result<(), whalerein_cloud_account::secrets::SecretError> {
            self.inner.delete(key)
        }
    }

    #[tokio::test]
    async fn a_keychain_save_failure_is_a_transient_cloud_error_cleared_by_the_next_save() {
        let extended = expiry_after(7200);
        let (origin, server) = serve_me_sequence(vec![
            (200, session_body(Some(extended))),
            (200, session_body(Some(extended))),
        ])
        .await;
        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        state.set_service_runtime(ServiceRuntime {
            data_dir: app.state_dir(),
            installation_id: crate::test_support::INSTALLATION.to_string(),
            configured: ServiceConfig {
                mode: Mode::Cloud,
                ..ServiceConfig::default()
            },
            account: Some(crate::auth::test_account("owner@example.test")),
            enrolled: true,
            ..ServiceRuntime::default()
        });
        let store = std::sync::Arc::new(SaveRefusalStore::new());
        let client = AccountClient::new(
            CloudEnvironment::Production,
            crate::test_support::INSTALLATION,
        )
        .with_api_origin(origin)
        .with_secret_store(store.clone());

        store.refuse_save(true);
        let failed = state
            .sync_cloud_with_client(&|| {}, true, false, &client)
            .await;
        let keychain_error = "The OS Keychain is unavailable. Unlock it and try again.";
        assert_eq!(failed, Err(keychain_error.to_string()));
        assert_eq!(
            state.service_settings().error.as_deref(),
            Some(keychain_error)
        );
        {
            let service = state.service();
            assert_eq!(
                service.error.as_deref(),
                Some(keychain_error),
                "a Keychain write refusal is a transient Cloud operation error"
            );
            assert_eq!(
                service.config_error, None,
                "a Keychain write refusal must not be classified as durable configuration damage"
            );
        }

        store.refuse_save(false);
        let recovered = state
            .sync_cloud_with_client(&|| {}, true, false, &client)
            .await;
        assert_eq!(recovered, Ok(()));
        assert_eq!(
            state.service_settings().error,
            None,
            "a later successful Keychain save clears the transient error"
        );
        assert_eq!(state.service().config_error, None);
        assert_eq!(state.service().error, None);
        server.await.unwrap();
    }

    /// Start an initialized Hub whose persisted Standalone profile cannot
    /// compose its relay at launch (the configured CA bundle is missing).
    /// Returns the app and the startup error surfaced through `ServiceSettings`.
    fn initialize_with_failed_standalone_relay() -> (MockApp, String) {
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let mut profile = crate::test_support::standalone_profile("wss://127.0.0.1:1/v1/ws");
        profile.display_name = "Broken CA Hub".to_string();
        profile.ca_pem_path = Some(dir.join("missing-standalone-ca.pem"));
        service::save_config(
            &dir,
            &ServiceConfig {
                mode: Mode::Standalone,
                standalone: Some(profile),
                ..ServiceConfig::default()
            },
        )
        .unwrap();
        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("Hub initialization");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");
        let fatal = app
            .state()
            .service_settings()
            .error
            .expect("startup relay composition failure is reported");
        assert!(
            fatal.contains("self-hosted CA"),
            "test setup expects the missing-CA composition failure, got {fatal:?}"
        );
        (app, fatal)
    }

    /// a startup relay composition failure belongs to the
    /// runtime, not to `service.json`. Saving the preference repairs the file
    /// but must not clear the warning while the relay is still uncomposed.
    #[test]
    fn startup_relay_error_is_a_runtime_error_not_a_config_file_error() {
        let _guard = env_lock();
        let (app, fatal) = initialize_with_failed_standalone_relay();
        let state = app.state();
        assert_eq!(
            state.service().config_error,
            None,
            "the persisted standalone selection is valid; relay composition failure is runtime state"
        );
        assert_eq!(
            state.runtime().expect("runtime").startup_error().as_deref(),
            Some(fatal.as_str()),
            "the runtime owns the startup composition error"
        );
        assert_eq!(
            state.service_settings().error.as_deref(),
            Some(fatal.as_str()),
            "the runtime startup error is still projected through ServiceSettings"
        );
        assert_eq!(
            state.service().error,
            None,
            "a composition failure is not misclassified as a transient Cloud error"
        );
    }

    #[test]
    fn startup_relay_error_survives_a_prevent_sleep_save() {
        let _guard = env_lock();
        let (app, fatal) = initialize_with_failed_standalone_relay();
        tauri::async_runtime::block_on(async {
            let state = app.state();
            assert_eq!(
                state.service_settings().error.as_deref(),
                Some(fatal.as_str())
            );
            assert!(
                state
                    .set_prevent_sleep(true)
                    .await
                    .expect("save preference"),
                "the keep-awake preference is persisted"
            );
            assert_eq!(
                state.service_settings().error.as_deref(),
                Some(fatal.as_str()),
                "saving keep-awake repairs service.json but must not hide that the startup relay was never composed"
            );
            assert_eq!(
                state.runtime().expect("runtime").startup_error().as_deref(),
                Some(fatal.as_str()),
                "the relay is still uncomposed after the preference save"
            );
            assert_eq!(
                state.service().config_error,
                None,
                "a valid save clears only durable config-file damage"
            );
            let saved = service::load_config(&app.state_dir())
                .unwrap()
                .expect("valid service.json");
            assert!(saved.prevent_sleep);
        });
    }

    #[test]
    fn startup_relay_error_survives_a_display_name_rename_and_clears_on_successful_recompose() {
        let _guard = env_lock();
        let (app, fatal) = initialize_with_failed_standalone_relay();
        tauri::async_runtime::block_on(async {
            let state = app.state();
            state
                .update_standalone_display_name(app.handle(), "Renamed Hall")
                .await
                .expect("rename");
            assert_eq!(
                state.service_settings().error.as_deref(),
                Some(fatal.as_str()),
                "renaming re-saves service.json but does not recompose the relay; the startup failure must stay visible"
            );
            assert_eq!(
                state.runtime().expect("runtime").startup_error().as_deref(),
                Some(fatal.as_str())
            );
            let saved = service::load_config(&app.state_dir())
                .unwrap()
                .expect("valid service.json");
            assert_eq!(
                saved
                    .standalone
                    .as_ref()
                    .map(|server| server.display_name.as_str()),
                Some("Renamed Hall")
            );

            // Actual recovery: a successful reconfigure composes a relay, which
            // clears the runtime startup error and therefore the warning.
            let switched = state
                .switch_service_mode(app.handle(), "cloud", "production")
                .await
                .expect("mode switch reconfigures the relay");
            assert_eq!(
                switched.error, None,
                "a successful recompose clears the startup relay error: {switched:?}"
            );
            assert_eq!(state.service_settings().error, None);
            assert_eq!(state.runtime().expect("runtime").startup_error(), None);
            assert_eq!(state.service().config_error, None);
        });
    }

    /// A completed browser sign-in must project Connecting while the gated
    /// post-login `/me` validation is in flight, then the real failure state.
    #[tokio::test]
    async fn post_login_validation_reports_connecting_until_the_gate_fails() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let server = {
            let entered = std::sync::Arc::clone(&entered);
            let release = std::sync::Arc::clone(&release);
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut reader = tokio::io::BufReader::new(&mut stream);
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                drop(reader);
                entered.notify_one();
                release.notified().await;
                let body = "{}";
                let reply = format!(
                    "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
                drop(stream);
            })
        };
        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        assert_eq!(
            state.runtime_snapshot().unwrap().cloud.state,
            whalerein_hub::runtime::CloudState::Stopped,
            "a signed-out Cloud launch is settled offline, not pending"
        );
        state.set_sign_in_view(SignInView::new(SignInState::Waiting), 7);
        let handle = app.handle();
        let client = memory_account_client(origin);
        let app_state: &AppState = &state;
        let login = finish_login(
            &handle,
            app_state,
            &client,
            7,
            false,
            Ok(crate::auth::test_account("owner@example.test")),
        );
        let probe = async {
            entered.notified().await;
            let observed = app_state
                .runtime_snapshot()
                .expect("runtime snapshot")
                .cloud
                .state;
            release.notify_one();
            observed
        };
        let ((), observed) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(login, probe)
        })
        .await
        .expect("the gated post-login sync completes");
        assert_eq!(
            observed,
            whalerein_hub::runtime::CloudState::Connecting,
            "the post-login changed notification must project Connecting while /me is in flight"
        );
        assert_eq!(
            app_state.runtime_snapshot().unwrap().cloud.state,
            whalerein_hub::runtime::CloudState::Stopped
        );
        assert_eq!(app_state.sign_in_status().state, SignInState::SignedIn);
        assert_eq!(
            app_state.service_settings().account_email.as_deref(),
            Some("owner@example.test")
        );
        assert_eq!(
            app_state.service_settings().error.as_deref(),
            Some("Could not reach WhaleRein Cloud. Check your connection and try again.")
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn an_in_flight_cloud_sync_reports_connecting_until_the_failure_is_known() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let server = {
            let entered = std::sync::Arc::clone(&entered);
            let release = std::sync::Arc::clone(&release);
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut reader = tokio::io::BufReader::new(&mut stream);
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                drop(reader);
                entered.notify_one();
                release.notified().await;
                let body = "{}";
                let reply = format!(
                    "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
                drop(stream);
            })
        };
        let app = MockApp::new();
        app.configure(
            Mode::Cloud,
            Some(crate::auth::test_account("owner@example.test")),
        );
        let runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        // A restorable account at launch: validation has not completed yet.
        assert_eq!(
            runtime.snapshot().cloud.state,
            whalerein_hub::runtime::CloudState::Connecting,
            "a signed-in Cloud launch must not project Disabled while validating"
        );
        state.set_service_runtime(ServiceRuntime {
            data_dir: app.state_dir(),
            installation_id: crate::test_support::INSTALLATION.to_string(),
            configured: ServiceConfig {
                mode: Mode::Cloud,
                ..ServiceConfig::default()
            },
            account: Some(crate::auth::test_account("owner@example.test")),
            enrolled: false,
            ..ServiceRuntime::default()
        });
        let client = memory_account_client(origin);
        let app_state: &AppState = &state;
        let sync = app_state.sync_cloud_with_client(&|| {}, true, false, &client);
        let probe = async {
            entered.notified().await;
            let observed = app_state
                .runtime_snapshot()
                .expect("runtime snapshot")
                .cloud
                .state;
            release.notify_one();
            observed
        };
        let (result, observed) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(sync, probe)
        })
        .await
        .expect("the gated Cloud sync completes");
        assert_eq!(
            observed,
            whalerein_hub::runtime::CloudState::Connecting,
            "an in-flight authenticated validation reports Connecting, not Disabled"
        );
        assert_ne!(observed, whalerein_hub::runtime::CloudState::Disabled);
        // The eventual failure is reported as Stopped with the transient error,
        // never left at Disabled/Connecting.
        assert!(result.is_err());
        assert_eq!(
            app_state.runtime_snapshot().unwrap().cloud.state,
            whalerein_hub::runtime::CloudState::Stopped
        );
        assert_eq!(
            app_state.service_settings().error.as_deref(),
            Some("Could not reach WhaleRein Cloud. Check your connection and try again.")
        );
        server.await.unwrap();
    }

    /// Service shapes the keep-awake contract distinguishes.
    #[derive(Clone, Copy)]
    enum SleepService {
        CloudSignedIn,
        CloudSignedOut,
        StandaloneEnrolled,
        StandaloneUnenrolled,
    }

    const SLEEP_INSTALLATION: &str = "sleep-test-installation";

    /// State wired to a running Hub, a temporary `service.json` directory and a
    /// fake sleep backend, so a test never creates a real power assertion.
    async fn sleep_harness(
        service: SleepService,
    ) -> (
        AppState,
        Arc<crate::sleep_guard::fake::FakeSleepBackend>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let hub = whalerein_hub::Hub::open(whalerein_hub::HubConfig::new(dir.path().join("host")))
            .unwrap();
        let (authority, mode) = match service {
            SleepService::CloudSignedIn | SleepService::CloudSignedOut => (
                whalerein_hub::AuthorityId::cloud("account", "workspace").unwrap(),
                whalerein_hub::ServiceMode::Cloud,
            ),
            SleepService::StandaloneEnrolled | SleepService::StandaloneUnenrolled => (
                whalerein_hub::AuthorityId::standalone(SLEEP_INSTALLATION).unwrap(),
                whalerein_hub::ServiceMode::Standalone,
            ),
        };
        hub.set_authority(authority, mode).unwrap();
        let identity = Arc::new(whalerein_hub::transport::crypto::HostIdentity::generate());
        let selection = match service {
            SleepService::CloudSignedIn | SleepService::CloudSignedOut => {
                ServiceSelection::cloud(false)
            }
            SleepService::StandaloneEnrolled | SleepService::StandaloneUnenrolled => {
                ServiceSelection::standalone()
            }
        };
        let runtime =
            Runtime::start_async(hub, identity, None, SLEEP_INSTALLATION, None, selection).await;

        let configured = match service {
            SleepService::CloudSignedIn | SleepService::CloudSignedOut => ServiceConfig {
                mode: Mode::Cloud,
                ..ServiceConfig::default()
            },
            SleepService::StandaloneEnrolled => ServiceConfig {
                mode: Mode::Standalone,
                standalone: Some(crate::test_support::local_profile()),
                ..ServiceConfig::default()
            },
            SleepService::StandaloneUnenrolled => ServiceConfig {
                mode: Mode::Standalone,
                ..ServiceConfig::default()
            },
        };
        let signed_in = matches!(service, SleepService::CloudSignedIn);
        let backend = Arc::new(crate::sleep_guard::fake::FakeSleepBackend::default());
        let state = AppState::new_with_sleep_backend(backend.clone());
        state.set_service_runtime(ServiceRuntime {
            data_dir: dir.path().to_path_buf(),
            installation_id: SLEEP_INSTALLATION.to_string(),
            host_name: Some("Sleep Test Hub".to_string()),
            fingerprint: None,
            configured,
            account: signed_in.then(|| crate::auth::test_account("owner@example.test")),
            enrolled: signed_in,
            config_error: None,
            error: None,
        });
        state.set_runtime(runtime);
        (state, backend, dir)
    }

    /// Register one synthetic Agent and turn its sharing switch on.
    async fn share_one_agent(state: &AppState) {
        use whalerein_hub::synthetic::{SyntheticAdapter, SyntheticInstanceSpec};

        state
            .hub()
            .unwrap()
            .register_adapter(Arc::new(SyntheticAdapter::new(vec![
                SyntheticInstanceSpec::new(
                    "synthetic-sleep",
                    "Synthetic · sleep",
                    "synthetic-sleep-fingerprint",
                    whalerein_hub::StoreKind::Isolated,
                ),
            ])))
            .unwrap();
        crate::commands::source_views(state).await.unwrap();
        state
            .toggle_owner_agent("synthetic-sleep", true)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn signed_out_and_unenrolled_services_never_hold_an_assertion() {
        // A signed-out Cloud Hub cannot even share an Agent, so the toggle must
        // stay inert.
        let (signed_out, backend, _dir) = sleep_harness(SleepService::CloudSignedOut).await;
        signed_out.set_prevent_sleep(true).await.unwrap();
        signed_out.sync_sleep_guard();
        assert!(!signed_out.sleep_guard_active());
        assert_eq!(backend.acquire_count(), 0);
        assert_eq!(backend.release_count(), 0);

        // An unenrolled Standalone Hub refuses sharing writes at the command
        // boundary, and even if the catalog already carries a checked row the
        // service gate alone must keep the assertion released.
        let (unenrolled, backend, _dir) = sleep_harness(SleepService::StandaloneUnenrolled).await;
        use whalerein_hub::{SyntheticAdapter, SyntheticInstanceSpec};
        let hub = unenrolled.hub().unwrap();
        hub.register_adapter(Arc::new(SyntheticAdapter::new(vec![
            SyntheticInstanceSpec::new(
                "synthetic-sleep",
                "Synthetic · sleep",
                "synthetic-sleep-fingerprint",
                whalerein_hub::StoreKind::Isolated,
            ),
        ])))
        .unwrap();
        let source = hub.discover().await.unwrap().remove(0);
        let registered = hub.attach(&source).await.unwrap();
        hub.set_checked(&registered.public_id, true).unwrap();
        unenrolled.set_prevent_sleep(true).await.unwrap();
        unenrolled.sync_sleep_guard();
        assert!(
            !unenrolled.sleep_guard_active(),
            "an unenrolled service must not hold an assertion"
        );
        assert_eq!(backend.acquire_count(), 0);
        assert_eq!(backend.release_count(), 0);
    }

    #[tokio::test]
    async fn a_shared_enrolled_service_holds_and_disabling_releases() {
        let (state, backend, dir) = sleep_harness(SleepService::StandaloneEnrolled).await;
        share_one_agent(&state).await;

        assert!(state.set_prevent_sleep(true).await.unwrap());
        assert!(state.sleep_guard_active());
        assert_eq!(backend.acquire_count(), 1);
        // The preference is durable.
        let persisted = service::load_config(dir.path()).unwrap().unwrap();
        assert!(persisted.prevent_sleep);

        // Repeated syncs are idempotent.
        state.sync_sleep_guard();
        assert_eq!(backend.acquire_count(), 1);

        assert!(!state.set_prevent_sleep(false).await.unwrap());
        assert!(!state.sleep_guard_active());
        assert_eq!(backend.release_count(), 1);
    }

    #[tokio::test]
    async fn unsharing_or_unenrolling_releases_the_assertion() {
        let (state, backend, _dir) = sleep_harness(SleepService::CloudSignedIn).await;
        share_one_agent(&state).await;
        state.set_prevent_sleep(true).await.unwrap();
        assert!(state.sleep_guard_active());

        state
            .toggle_owner_agent("synthetic-sleep", false)
            .await
            .unwrap();
        assert!(!state.sleep_guard_active());
        assert_eq!(backend.release_count(), 1);

        // Sharing again with the toggle still on reacquires.
        state
            .toggle_owner_agent("synthetic-sleep", true)
            .await
            .unwrap();
        assert!(state.sleep_guard_active());
        assert_eq!(backend.acquire_count(), 2);

        // Signing out (the account disappears) releases.
        state.service().account = None;
        state.sync_sleep_guard();
        assert!(!state.sleep_guard_active());
        assert_eq!(backend.release_count(), 2);
    }

    #[tokio::test]
    async fn standalone_unenroll_releases_the_assertion() {
        let (state, backend, _dir) = sleep_harness(SleepService::StandaloneEnrolled).await;
        share_one_agent(&state).await;
        state.set_prevent_sleep(true).await.unwrap();
        assert!(state.sleep_guard_active());

        state.service().configured.standalone = None;
        state.sync_sleep_guard();
        assert!(!state.sleep_guard_active());
        assert_eq!(backend.release_count(), 1);
    }

    #[tokio::test]
    async fn shutdown_releases_a_held_assertion() {
        let (state, backend, _dir) = sleep_harness(SleepService::StandaloneEnrolled).await;
        share_one_agent(&state).await;
        state.set_prevent_sleep(true).await.unwrap();
        assert!(state.sleep_guard_active());

        state.shutdown();
        assert!(!state.sleep_guard_active());
        assert_eq!(backend.release_count(), 1);
    }

    /// Public self-signed test CA, matching the `service` and
    /// `standalone_journey` fixtures. No private key is stored here.
    const TEST_CA_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIC+DCCAeCgAwIBAgIUVMN6tW7JM72dYWXmTs1g7G3omGMwDQYJKoZIhvcNAQEL
BQAwHDEaMBgGA1UEAwwRV2hhbGVSZWluIFRlc3QgQ0EwHhcNMjYxMjIzMDI0NzUx
WhcNMzYxMjIwMDI0NzUxWjAcMRowGAYDVQQDDBFXaGFsZVJlaW4gVGVzdCBDQTCC
ASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBANfTmwh+SlSVYWG1Vd9OGW3G
6CCK4IsfJfZltM5Nu146oClL/+r/IA4ozedH4IYi6+1PYdftM8byfDhvOEtr5G6I
CQ6OFPb8Wpaan+D9dvz/qW2hXOH8a6CLu2TUISVVI6WqXUYkho67BqP3wc7nwjJS
OBq5WrS4BO5T7WRx3KWLSWpiUuGm1i8TemTvsPF4wa1ehWer8gK0tsbVHyT8jTSi
YYMdnteo96yB2mQbr10ctHI4UK44u2VRgwsWYRvqUIH/+MRAl/kM2FJT3Jmkr8Bn
bGxpwQiXM69Gwa4xK4Gs/GK3pGpiMgVEe0Vt1MkmXHj2oQMQ3dM4RSv9Wn+JuCEC
AwEAAaMyMDAwHQYDVR0OBBYEFP383oxuPuSwbammJ1qaKSxs0nZ4MA8GA1UdEwEB
/wQFMAMBAf8wDQYJKoZIhvcNAQELBQADggEBABcDc2WaoOuXPPMK0uILJ/vxa75q
O/gz4zZk9NgFLjt1FA2nRq0YZH8jIalNk6l2bcMzmQyhk68vZigv1Vh6GG2Tq6xQ
01cLFMykUM+MoI5POvjWIdH2rF522GxDOivkg/a+0Igxkb8pTUtSaAD1M+Txnxop
4KEaSzb4MVxcV38zaTIDDH0WilRve/YIvvbaUUaOyjIyoStyIUCV4e3e47Asym10
+rObgaSFEap7nQp8X6JCq0p+IztDEM1KrjUAbOQyw4mSjSGodi/PQVYU6xeBPjpl
OVHgG+hy6do2uQOy09l48IkmNlv6q9DNXDCkwYx9pPJmuAI3P9Mh7I5c0z4=
-----END CERTIFICATE-----
";

    /// A valid but byte-distinct CA bundle, so overwriting A's bundle with B's
    /// is observable even though both parse as trust anchors.
    fn second_test_ca_bundle() -> String {
        format!("{TEST_CA_PEM}{TEST_CA_PEM}")
    }

    /// Generation CA bundles written by `service::save_standalone_ca`.
    fn standalone_ca_generation_files(data_dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut files: Vec<_> = std::fs::read_dir(data_dir)
            .expect("state directory")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with("standalone-ca-") && name.ends_with(".pem")
                    })
            })
            .collect();
        files.sort();
        files
    }

    /// Replace `service.json` with a non-empty directory so only the profile
    /// commit fails deterministically: CA generation writes in the same state
    /// directory still succeed. Returns the previous persisted bytes.
    fn block_service_config_write(data_dir: &std::path::Path) -> Vec<u8> {
        let config_path = data_dir.join(service::SERVICE_FILE);
        let saved = std::fs::read(&config_path).expect("previously persisted service.json");
        std::fs::remove_file(&config_path).expect("release service.json");
        std::fs::create_dir(&config_path).expect("blocking directory at service.json");
        std::fs::write(config_path.join("not-a-file"), b"blocks atomic replace")
            .expect("blocker content");
        saved
    }

    fn unblock_service_config_write(data_dir: &std::path::Path, saved: &[u8]) {
        let config_path = data_dir.join(service::SERVICE_FILE);
        std::fs::remove_dir_all(&config_path).expect("remove blocking directory");
        std::fs::write(&config_path, saved).expect("restore service.json");
    }

    /// a rename to a valid 65-120 byte name must persist, project and
    /// report the same 64-byte-clamped value that Access's directory accepts.
    #[tokio::test]
    async fn standalone_wire_budget_rename_keeps_local_and_directory_names_in_sync() {
        let (app, runtime) = crate::test_support::enrolled_standalone_app().await;
        let state = app.state();
        for name in ["界".repeat(21), "a".repeat(64)] {
            assert!(name.len() <= service::DISPLAY_NAME_LIMIT);
            assert!(service::normalize_display_name(&name).is_ok());

            state
                .update_standalone_display_name(app.handle(), &name)
                .await
                .expect("a name within the 64-byte wire budget is accepted");

            let directory = runtime
                .router()
                .expect("composed Standalone router")
                .host_directory()
                .0;
            assert_eq!(
                directory, name,
                "the Host directory must carry the exact accepted name"
            );
            assert!(directory.len() <= service::ENROLL_DISPLAY_NAME_LIMIT);
            let settings = state.service_settings();
            assert_eq!(
                settings
                    .standalone
                    .as_ref()
                    .map(|server| server.display_name.as_str()),
                Some(name.as_str()),
                "local Settings must show the same name as the directory"
            );
            assert_eq!(settings.host_name.as_deref(), Some(name.as_str()));
            let persisted = service::load_config(&app.state_dir())
                .unwrap()
                .expect("persisted profile");
            assert_eq!(
                persisted
                    .standalone()
                    .map(|server| server.display_name.as_str()),
                Some(name.as_str()),
                "the persisted profile must own the exact accepted name"
            );
        }
        // Empty/whitespace and over-64-byte owner input are rejected, not
        // silently truncated.
        assert_eq!(
            state
                .update_standalone_display_name(app.handle(), "   ")
                .await
                .unwrap_err(),
            "Enter a display name."
        );
        for too_long in ["界".repeat(22), "a".repeat(service::DISPLAY_NAME_LIMIT + 1)] {
            assert!(state
                .update_standalone_display_name(app.handle(), &too_long)
                .await
                .unwrap_err()
                .contains("at most 64 bytes"));
        }
    }

    /// Initial enrollment through the profile-commit path must reject
    /// over-64-byte names and persist valid 64-byte names identically.
    #[tokio::test]
    async fn standalone_wire_budget_initial_enrollment_persists_the_canonical_name() {
        let (app, runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let mut over = crate::test_support::local_profile();
        over.display_name = "界".repeat(30);
        assert!(state
            .connect_standalone_server(app.handle(), over, None)
            .await
            .unwrap_err()
            .contains("at most 64 bytes"));

        let name = "界".repeat(21);
        let mut profile = crate::test_support::local_profile();
        profile.display_name = name.clone();

        state
            .connect_standalone_server(app.handle(), profile, None)
            .await
            .expect("initial Standalone enrollment");

        assert_eq!(
            runtime
                .router()
                .expect("composed Standalone router")
                .host_directory()
                .0,
            name,
            "the initial HostReady directory must match the accepted name"
        );
        let settings = state.service_settings();
        assert_eq!(
            settings
                .standalone
                .as_ref()
                .map(|server| server.display_name.as_str()),
            Some(name.as_str())
        );
        assert_eq!(settings.host_name.as_deref(), Some(name.as_str()));
        let persisted = service::load_config(&app.state_dir())
            .unwrap()
            .expect("persisted profile");
        assert_eq!(
            persisted
                .standalone()
                .map(|server| server.display_name.as_str()),
            Some(name.as_str()),
            "initial enrollment must persist the accepted name locally"
        );
    }

    /// a profile persisted by an older build with a 90-byte name is
    /// clamped on load so local windows, HostReady and the next save agree.
    #[test]
    fn standalone_wire_budget_legacy_profile_is_clamped_on_load_and_next_save() {
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let name = "界".repeat(30);
        let expected = service::enroll_display_name(&name);
        let mut profile = crate::test_support::local_profile();
        profile.display_name = name.clone();
        let legacy = ServiceConfig {
            mode: Mode::Standalone,
            standalone: Some(profile),
            ..ServiceConfig::default()
        };
        // Write the raw shape an older build left on disk; `save_config` is not
        // used so the load boundary itself is what gets exercised.
        std::fs::write(
            dir.join(service::SERVICE_FILE),
            serde_json::to_vec_pretty(&legacy).unwrap(),
        )
        .unwrap();

        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("Hub initialization");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.state();
        let runtime = state.runtime().expect("runtime");
        assert_eq!(
            runtime
                .router()
                .expect("composed Standalone router")
                .host_directory()
                .0,
            expected,
            "a legacy over-budget persisted name must be clamped before HostReady"
        );
        let settings = state.service_settings();
        assert_eq!(
            settings
                .standalone
                .as_ref()
                .map(|server| server.display_name.as_str()),
            Some(expected.as_str()),
            "local Settings must not keep a longer legacy name than the directory"
        );
        assert_eq!(settings.host_name.as_deref(), Some(expected.as_str()));

        tauri::async_runtime::block_on(async {
            state
                .set_prevent_sleep(true)
                .await
                .expect("save preference");
        });
        let persisted = service::load_config(&dir).unwrap().expect("persisted");
        assert_eq!(
            persisted
                .standalone()
                .map(|server| server.display_name.as_str()),
            Some(expected.as_str()),
            "the next save must persist the clamped legacy name"
        );
        tauri::async_runtime::block_on(state.shutdown_gracefully());
    }

    /// A name whose normalized form exceeds 64 UTF-8 bytes (such as 63 ASCII
    /// bytes + space + `b`) is rejected on rename/enrollment rather than
    /// silently truncated, while legacy persisted profiles with that shape are
    /// trimmed on load and next save.
    #[tokio::test]
    async fn standalone_boundary_space_rename_and_enrollment_reject_over_budget() {
        let (app, _runtime) = crate::test_support::enrolled_standalone_app().await;
        let state = app.state();
        let raw = format!("{} b", "a".repeat(63));
        assert_eq!(raw.len(), 65);
        assert!(state
            .update_standalone_display_name(app.handle(), &raw)
            .await
            .unwrap_err()
            .contains("at most 64 bytes"));

        let mut profile = crate::test_support::local_profile();
        profile.display_name = raw;
        assert!(state
            .connect_standalone_server(app.handle(), profile, None)
            .await
            .unwrap_err()
            .contains("at most 64 bytes"));
    }

    /// a legacy persisted profile whose normalized name was
    /// `"a"*63 + " b"` must be trimmed to the canonical 63-byte value on load
    /// and on the next save, not keep the invisible boundary space per restart.
    #[test]
    fn standalone_boundary_space_legacy_profile_is_trimmed_on_load_and_save() {
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let raw = format!("{} b", "a".repeat(63));
        let expected = "a".repeat(63);
        let mut profile = crate::test_support::local_profile();
        profile.display_name = raw;
        let legacy = ServiceConfig {
            mode: Mode::Standalone,
            standalone: Some(profile),
            ..ServiceConfig::default()
        };
        // Raw persisted shape an older/normalized build may have written; the
        // load boundary itself must canonicalize it.
        std::fs::write(
            dir.join(service::SERVICE_FILE),
            serde_json::to_vec_pretty(&legacy).unwrap(),
        )
        .unwrap();

        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("Hub initialization");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.state();
        let runtime = state.runtime().expect("runtime");
        let directory = runtime
            .router()
            .expect("composed Standalone router")
            .host_directory()
            .0;
        assert_eq!(
            directory, expected,
            "legacy boundary-space names must be trimmed before HostReady"
        );
        assert_eq!(directory, directory.trim());
        let settings = state.service_settings();
        assert_eq!(
            settings
                .standalone
                .as_ref()
                .map(|server| server.display_name.as_str()),
            Some(expected.as_str())
        );
        assert_eq!(settings.host_name.as_deref(), Some(expected.as_str()));

        tauri::async_runtime::block_on(async {
            state
                .set_prevent_sleep(true)
                .await
                .expect("save preference");
        });
        let persisted = service::load_config(&dir).unwrap().expect("persisted");
        assert_eq!(
            persisted
                .standalone()
                .map(|server| server.display_name.as_str()),
            Some(expected.as_str()),
            "the next save must persist the trimmed canonical legacy name"
        );
        assert_eq!(
            service::normalize_standalone_display_name(&expected).unwrap(),
            expected
        );
        tauri::async_runtime::block_on(state.shutdown_gracefully());
    }

    /// a rebind that fails to commit `service.json` must leave the
    /// previous profile's CA bundle and active settings untouched, even when
    /// the new enrollment supplies a different CA.
    #[tokio::test]
    async fn standalone_ca_commit_failed_rebind_with_new_ca_keeps_previous_ca() {
        let (app, runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let profile_a = crate::test_support::standalone_profile("ws://127.0.0.1:1/v1/ws");
        state
            .connect_standalone_server(app.handle(), profile_a, Some(TEST_CA_PEM))
            .await
            .expect("enroll profile A with CA A");
        let data_dir = app.state_dir();
        let config_a = service::load_config(&data_dir).unwrap().unwrap();
        let server_a = config_a.standalone().expect("profile A").clone();
        let old_ca_path = server_a.ca_pem_path.clone().expect("A has a CA");
        assert_eq!(std::fs::read(&old_ca_path).unwrap(), TEST_CA_PEM.as_bytes());
        let before = state.service_settings();

        let saved_config = block_service_config_write(&data_dir);
        let ca_b = second_test_ca_bundle();
        let profile_b = crate::test_support::standalone_profile("ws://127.0.0.1:2/v1/ws");
        let error = state
            .connect_standalone_server(app.handle(), profile_b, Some(ca_b.as_str()))
            .await
            .expect_err("service.json cannot be replaced while blocked");
        assert!(!error.is_empty());

        assert_eq!(
            state.service_settings().standalone,
            before.standalone,
            "the still-active profile A must remain current"
        );
        assert_eq!(state.service_settings().host_name, before.host_name);
        assert_eq!(state.service_settings().mode, "standalone");
        assert_eq!(
            std::fs::read(&old_ca_path).expect("old CA bundle still present"),
            TEST_CA_PEM.as_bytes(),
            "a failed config commit must not overwrite A's CA bundle with B's"
        );
        assert_eq!(
            standalone_ca_generation_files(&data_dir)
                .into_iter()
                .filter(|path| path != &old_ca_path)
                .collect::<Vec<_>>(),
            Vec::<std::path::PathBuf>::new(),
            "a staged CA bundle must be removed after a failed config commit"
        );

        unblock_service_config_write(&data_dir, &saved_config);
        let restored = service::load_config(&data_dir).unwrap().unwrap();
        assert_eq!(restored.standalone(), Some(&server_a));
        assert_eq!(
            service::read_standalone_ca(restored.standalone().unwrap()).unwrap(),
            Some(TEST_CA_PEM.as_bytes().to_vec()),
            "profile A must still trust its original CA after the failed rebind"
        );
        assert!(runtime.router().is_ok(), "A's live relay remains composed");
    }

    #[tokio::test]
    async fn failed_standalone_rebind_clears_router_active_pairing_token() {
        let (app, runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let profile_a = crate::test_support::standalone_profile("ws://127.0.0.1:1/v1/ws");
        state
            .connect_standalone_server(app.handle(), profile_a, Some(TEST_CA_PEM))
            .await
            .expect("enroll profile A");
        let router = runtime.router().expect("active Standalone router");
        let selection = state
            .pairing_selection()
            .expect("Standalone pairing selection");
        let epoch = state.clear_pairing_invitation(Some(router.as_ref()));
        assert!(
            state
                .install_pending_pairing(
                    epoch,
                    &selection,
                    PendingPairing {
                        expires_at_unix_ms: 4_102_444_800_000,
                        paired: None,
                    },
                )
                .await
        );
        let token_hash = "deadbeef0123456789abcdef0123456789abcdef0123456789abcdef01234567";
        assert!(state.bind_pairing_invitation(
            epoch,
            router.as_ref(),
            token_hash.to_string(),
            Arc::new(|_| {}),
        ));
        assert_eq!(router.active_pairing_token().as_deref(), Some(token_hash));

        // Fail connect_standalone_server before runtime bind (invalid CA PEM)
        // after clear_pending_pairing() has run.
        let profile_b = crate::test_support::standalone_profile("ws://127.0.0.1:2/v1/ws");
        let error = state
            .connect_standalone_server(app.handle(), profile_b, Some("not-a-valid-ca-pem"))
            .await
            .expect_err("invalid CA PEM must fail before bind");
        assert!(!error.is_empty());

        // pending_pairing was cleared, so the active router's single-use
        // pairing token must also be disarmed.
        assert!(state
            .pending_pairing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_none());
        assert_eq!(
            router.active_pairing_token(),
            None,
            "HostRouter::active_pairing_token must not stay armed after clear_pending_pairing"
        );

        // Same-class check: disconnect_standalone_server failing save_config
        // before runtime disconnect must also disarm the active router token.
        let epoch2 = state.clear_pairing_invitation(Some(router.as_ref()));
        assert!(
            state
                .install_pending_pairing(
                    epoch2,
                    &selection,
                    PendingPairing {
                        expires_at_unix_ms: 4_102_444_800_000,
                        paired: None,
                    },
                )
                .await
        );
        assert!(state.bind_pairing_invitation(
            epoch2,
            router.as_ref(),
            token_hash.to_string(),
            Arc::new(|_| {}),
        ));
        assert_eq!(router.active_pairing_token().as_deref(), Some(token_hash));
        let data_dir = app.state_dir();
        let saved_config = block_service_config_write(&data_dir);
        let disconnect_err = state
            .disconnect_standalone_server(app.handle())
            .await
            .expect_err("disconnect must fail when service.json write is blocked");
        assert!(!disconnect_err.is_empty());
        unblock_service_config_write(&data_dir, &saved_config);
        assert_eq!(
            router.active_pairing_token(),
            None,
            "HostRouter::active_pairing_token must be disarmed even when disconnect fails before reconfigure"
        );
    }

    /// a rebind to a server without a custom CA must not delete the
    /// previous profile's CA bundle before `service.json` commits.
    #[tokio::test]
    async fn standalone_ca_commit_failed_rebind_without_ca_keeps_previous_ca() {
        let (app, runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let profile_a = crate::test_support::standalone_profile("ws://127.0.0.1:1/v1/ws");
        state
            .connect_standalone_server(app.handle(), profile_a, Some(TEST_CA_PEM))
            .await
            .expect("enroll profile A with CA A");
        let data_dir = app.state_dir();
        let config_a = service::load_config(&data_dir).unwrap().unwrap();
        let server_a = config_a.standalone().expect("profile A").clone();
        let old_ca_path = server_a.ca_pem_path.clone().expect("A has a CA");
        assert_eq!(std::fs::read(&old_ca_path).unwrap(), TEST_CA_PEM.as_bytes());
        let before = state.service_settings();

        let saved_config = block_service_config_write(&data_dir);
        let mut profile_b = crate::test_support::standalone_profile("ws://127.0.0.1:2/v1/ws");
        profile_b.display_name = "No CA Server".to_string();
        let error = state
            .connect_standalone_server(app.handle(), profile_b, None)
            .await
            .expect_err("service.json cannot be replaced while blocked");
        assert!(!error.is_empty());

        assert_eq!(
            state.service_settings().standalone,
            before.standalone,
            "the still-active profile A must remain current"
        );
        assert_eq!(state.service_settings().host_name, before.host_name);
        assert_eq!(
            std::fs::read(&old_ca_path).expect("old CA bundle still present"),
            TEST_CA_PEM.as_bytes(),
            "a failed no-CA rebind must not delete A's CA bundle"
        );

        unblock_service_config_write(&data_dir, &saved_config);
        let restored = service::load_config(&data_dir).unwrap().unwrap();
        assert_eq!(restored.standalone(), Some(&server_a));
        assert_eq!(
            service::read_standalone_ca(restored.standalone().unwrap()).unwrap(),
            Some(TEST_CA_PEM.as_bytes().to_vec()),
            "profile A must still trust its original CA after the failed rebind"
        );
        assert!(runtime.router().is_ok(), "A's live relay remains composed");
    }

    /// the exact reported install: profile A persisted with its bundle
    /// at the legacy fixed `<data_dir>/standalone-ca.pem`; a failed rebind to B
    /// with a new CA must leave that file and A's settings intact.
    #[test]
    fn standalone_ca_commit_failed_rebind_keeps_legacy_fixed_ca() {
        let _guard = env_lock();
        let app = MockApp::new();
        let dir = app.state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let legacy_ca_path = dir.join(service::STANDALONE_CA_FILE);
        std::fs::write(&legacy_ca_path, TEST_CA_PEM).unwrap();
        let mut profile_a = crate::test_support::local_profile();
        profile_a.display_name = "Legacy CA Hub".to_string();
        profile_a.ca_pem_path = Some(legacy_ca_path.clone());
        service::save_config(
            &dir,
            &ServiceConfig {
                mode: Mode::Standalone,
                standalone: Some(profile_a.clone()),
                ..ServiceConfig::default()
            },
        )
        .unwrap();
        std::env::set_var("WHALEREIN_HUB_STATE_DIR", &dir);
        initialize(&app.handle()).expect("Hub initialization");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");

        let state = app.state();
        tauri::async_runtime::block_on(async {
            let runtime = state.runtime().expect("runtime");
            assert_eq!(
                runtime
                    .router()
                    .expect("composed Standalone router")
                    .host_directory()
                    .0,
                "Legacy CA Hub"
            );
            let before = state.service_settings();
            let saved_config = block_service_config_write(&dir);
            let ca_b = second_test_ca_bundle();
            let profile_b = crate::test_support::standalone_profile("ws://127.0.0.1:2/v1/ws");
            let error = state
                .connect_standalone_server(app.handle(), profile_b, Some(ca_b.as_str()))
                .await
                .expect_err("service.json cannot be replaced while blocked");
            assert!(!error.is_empty());
            assert_eq!(
                state.service_settings().standalone,
                before.standalone,
                "the legacy profile A must remain current after the failed save"
            );
            assert_eq!(
                std::fs::read(&legacy_ca_path).expect("legacy CA bundle still present"),
                TEST_CA_PEM.as_bytes(),
                "a failed rebind must not overwrite the legacy fixed CA bundle"
            );

            unblock_service_config_write(&dir, &saved_config);
            let restored = service::load_config(&dir).unwrap().unwrap();
            assert_eq!(restored.standalone(), Some(&profile_a));
            assert_eq!(
                service::read_standalone_ca(restored.standalone().unwrap()).unwrap(),
                Some(TEST_CA_PEM.as_bytes().to_vec()),
                "the legacy profile must still trust its original bundle"
            );
            state.shutdown_gracefully().await;
        });
    }

    /// successful flows still work with generation CA
    /// files - same-server rename keeps the bundle, rebind with a new CA swaps
    /// it only after commit, persisted state survives a restart, and a no-CA
    /// rebind removes the previous bundle only after commit.
    #[tokio::test]
    async fn standalone_ca_commit_preserves_ca_across_rename_and_rebind() {
        let (app, runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let profile_a = crate::test_support::standalone_profile("ws://127.0.0.1:1/v1/ws");
        state
            .connect_standalone_server(app.handle(), profile_a, Some(TEST_CA_PEM))
            .await
            .expect("enroll profile A with CA A");
        let data_dir = app.state_dir();
        let ca_path_a = service::load_config(&data_dir)
            .unwrap()
            .unwrap()
            .standalone()
            .unwrap()
            .ca_pem_path
            .clone()
            .expect("A has a CA");
        assert!(ca_path_a.starts_with(&data_dir));
        assert_ne!(
            ca_path_a,
            data_dir.join(service::STANDALONE_CA_FILE),
            "a new CA bundle must use its own generation file, not the legacy fixed name"
        );
        assert!(standalone_ca_generation_files(&data_dir).contains(&ca_path_a));
        assert_eq!(std::fs::read(&ca_path_a).unwrap(), TEST_CA_PEM.as_bytes());

        // Same-server rename: profile CA path and bytes stay; directory and
        // local projection follow the renamed value.
        state
            .update_standalone_display_name(app.handle(), "  Renamed   Hall ")
            .await
            .expect("rename A");
        let renamed = service::load_config(&data_dir)
            .unwrap()
            .unwrap()
            .standalone()
            .unwrap()
            .clone();
        assert_eq!(renamed.display_name, "Renamed Hall");
        assert_eq!(renamed.ca_pem_path.as_deref(), Some(ca_path_a.as_path()));
        assert_eq!(std::fs::read(&ca_path_a).unwrap(), TEST_CA_PEM.as_bytes());
        assert_eq!(
            state.service_settings().host_name.as_deref(),
            Some("Renamed Hall")
        );
        assert_eq!(runtime.router().unwrap().host_directory().0, "Renamed Hall");

        // Rebind to B with a new CA: B's generation bundle is committed with
        // the profile, and A's bundle is removed only after that commit.
        let ca_b = second_test_ca_bundle();
        let mut profile_b = crate::test_support::standalone_profile("ws://127.0.0.1:2/v1/ws");
        profile_b.display_name = "Server B".to_string();
        state
            .connect_standalone_server(app.handle(), profile_b, Some(ca_b.as_str()))
            .await
            .expect("rebind profile B with CA B");
        let config_b = service::load_config(&data_dir).unwrap().unwrap();
        let server_b = config_b.standalone().expect("profile B").clone();
        assert_eq!(server_b.ws_url, "ws://127.0.0.1:2/v1/ws");
        assert_eq!(server_b.display_name, "Server B");
        let ca_path_b = server_b.ca_pem_path.clone().expect("B has a CA");
        assert_ne!(ca_path_b, ca_path_a, "B's CA must use its own file");
        assert!(
            !ca_path_a.exists(),
            "A's CA bundle is removed only after B's profile commit"
        );
        assert_eq!(std::fs::read(&ca_path_b).unwrap(), ca_b.as_bytes());
        assert_eq!(
            standalone_ca_generation_files(&data_dir),
            vec![ca_path_b.clone()]
        );
        // A restart reads B's committed profile and bundle.
        let restored = service::load_config(&data_dir).unwrap().unwrap();
        assert_eq!(restored.standalone(), Some(&server_b));
        assert_eq!(
            service::read_standalone_ca(restored.standalone().unwrap())
                .unwrap()
                .as_deref(),
            Some(ca_b.as_bytes())
        );
        assert_eq!(runtime.router().unwrap().host_directory().0, "Server B");

        // Rebind to C without a CA: the committed no-CA profile removes B's
        // bundle; the directory returns to the machine name.
        let profile_c = crate::test_support::standalone_profile("ws://127.0.0.1:3/v1/ws");
        state
            .connect_standalone_server(app.handle(), profile_c, None)
            .await
            .expect("rebind profile C without CA");
        let config_c = service::load_config(&data_dir).unwrap().unwrap();
        let server_c = config_c.standalone().expect("profile C");
        assert_eq!(server_c.ws_url, "ws://127.0.0.1:3/v1/ws");
        assert_eq!(server_c.ca_pem_path, None);
        assert!(
            !ca_path_b.exists(),
            "a no-CA rebind removes the previous bundle only after commit"
        );
        assert!(standalone_ca_generation_files(&data_dir).is_empty());
        assert_eq!(service::read_standalone_ca(server_c).unwrap(), None);
        assert_eq!(runtime.router().unwrap().host_directory().0, "Test Hub");

        // Enroll D with a CA and disconnect: the cleared profile commits first,
        // then its generation bundle is removed and the local name resets.
        let profile_d = crate::test_support::standalone_profile("ws://127.0.0.1:4/v1/ws");
        state
            .connect_standalone_server(app.handle(), profile_d, Some(TEST_CA_PEM))
            .await
            .expect("enroll profile D with CA D");
        let ca_path_d = service::load_config(&data_dir)
            .unwrap()
            .unwrap()
            .standalone()
            .unwrap()
            .ca_pem_path
            .clone()
            .expect("D has a CA");
        assert!(ca_path_d.exists());
        state
            .disconnect_standalone_server(app.handle())
            .await
            .expect("disconnect D");
        assert!(
            !ca_path_d.exists(),
            "disconnect removes the disconnected profile's generation CA bundle"
        );
        assert!(service::load_config(&data_dir)
            .unwrap()
            .unwrap()
            .standalone()
            .is_none());
        assert_eq!(
            state.service_settings().host_name,
            Some(service::host_name())
        );
    }
}
