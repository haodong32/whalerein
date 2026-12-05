//! Process-local Hub state owned by the tray.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager};
use whalerein_hub::cloud::CloudError;
use whalerein_hub::runtime::RuntimeSnapshot;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::{AuthorityId, Hub, HubConfig, ServiceMode};

use crate::auth::{self, Account, AccountClient, SignInState, SignInView};
use crate::runtime::Runtime;
use crate::service::{self, CloudEnvironment, Mode, ServiceConfig, ServiceRuntime};

/// One source the tray has discovered, cached so the UI can attach it later.
pub struct Discovered {
    pub source: whalerein_hub::DiscoveredSource,
}

/// Shared tray state. The Hub is absent only when startup failed; the error is
/// kept so the UI can explain the failure instead of crashing.
pub struct AppState {
    runtime: Mutex<Option<Arc<Runtime>>>,
    startup_error: Mutex<Option<String>>,
    pub(crate) discovery: Mutex<Vec<Discovered>>,
    pub(crate) pairing_expiry: Mutex<Option<i64>>,
    service: Mutex<ServiceRuntime>,
    service_ops: tokio::sync::Mutex<()>,
    cloud_wake: tokio::sync::Notify,
    sign_in: Mutex<SignInAttempt>,
    products: crate::products::ProductRegistry,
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

impl AppState {
    pub fn new() -> Self {
        Self {
            runtime: Mutex::new(None),
            startup_error: Mutex::new(None),
            discovery: Mutex::new(Vec::new()),
            pairing_expiry: Mutex::new(None),
            service: Mutex::new(ServiceRuntime::default()),
            service_ops: tokio::sync::Mutex::new(()),
            cloud_wake: tokio::sync::Notify::new(),
            sign_in: Mutex::new(SignInAttempt::default()),
            products: crate::products::ProductRegistry::new(),
        }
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

    pub fn set_startup_error(&self, error: impl Into<String>) {
        *self
            .startup_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error.into());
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

    pub fn service_settings(&self) -> service::ServiceSettings {
        self.service().settings()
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

    pub async fn begin_cloud_sign_in(
        &self,
        app: AppHandle,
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

    pub async fn sign_out_cloud(&self, app: AppHandle) -> Result<bool, String> {
        self.sign_out_cloud_with(&|| changed(&app)).await
    }

    async fn sign_out_cloud_with(&self, notify: &(impl Fn() + Sync)) -> Result<bool, String> {
        let _guard = self.service_ops.lock().await;
        self.cancel_cloud_sign_in();
        let runtime = self.runtime()?;
        let selection = self.selection()?;
        if selection.config.mode != Mode::Cloud {
            return Err("The Hub is not using Cloud.".to_string());
        }
        // Fence remote traffic before any potentially slow Account Service request.
        let stopped = runtime
            .reconfigure(&selection.installation_id, None, None)
            .await;
        let account = {
            let mut service = self.service();
            service.enrolled = false;
            service.error = None;
            service.account.take()
        };
        self.sign_in().view = SignInView::default();
        notify();

        let client = selection.client();
        // Erase local credentials even if the Account Service cannot be reached.
        let local_broker =
            service::remove_credential(&selection.data_dir, selection.config.environment);
        let local_account = client.clear().map_err(|error| error.message().to_string());
        let remote = match account {
            Some(account) => {
                let disabled = match service::enrollment_client(
                    selection.config.environment,
                    &selection.installation_id,
                    (*runtime.identity()).clone(),
                ) {
                    Ok(host) => host.disable_host(account.bearer()).await.is_ok(),
                    Err(_) => false,
                };
                client.revoke(&account).await;
                disabled
            }
            None => true,
        };
        stopped?;
        local_broker?;
        local_account?;
        Ok(remote)
    }

    pub async fn switch_service_mode(
        &self,
        app: AppHandle,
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
        let runtime = self.runtime()?;
        selection.config.mode = mode;
        selection.config.environment = environment;
        service::save_config(&selection.data_dir, &selection.config)?;
        self.cancel_cloud_sign_in();
        let (account, view) = if mode == Mode::Cloud {
            load_account(&selection)
        } else {
            (None, SignInView::default())
        };
        let relay = (mode == Mode::Standalone)
            .then(|| selection.config.relay())
            .flatten();
        let result = runtime
            .reconfigure(&selection.installation_id, None, relay.as_deref())
            .await;
        self.sign_in().view = view;
        {
            let mut service = self.service();
            service.configured = selection.config;
            service.account = account;
            service.enrolled = false;
            service.error = result.as_ref().err().cloned();
        }
        self.cloud_wake.notify_one();
        changed(&app);
        result?;
        Ok(self.service_settings())
    }

    pub async fn set_standalone_relay(&self, app: AppHandle, address: &str) -> Result<(), String> {
        let address = address.trim();
        if !address.is_empty() {
            service::split_relay(address)?;
        }
        let _guard = self.service_ops.lock().await;
        let mut selection = self.selection()?;
        if selection.config.mode != Mode::Standalone {
            return Err("Switch to Standalone before changing the relay.".to_string());
        }
        let runtime = self.runtime()?;
        selection.config.standalone_relay = (!address.is_empty()).then(|| address.to_string());
        service::save_config(&selection.data_dir, &selection.config)?;
        let relay = selection.config.relay();
        let result = runtime
            .reconfigure(&selection.installation_id, None, relay.as_deref())
            .await;
        {
            let mut service = self.service();
            service.configured = selection.config;
            service.error = result.as_ref().err().cloned();
        }
        changed(&app);
        result
    }

    pub async fn retry_cloud(&self, app: AppHandle) -> Result<(), String> {
        let _guard = self.service_ops.lock().await;
        self.sync_cloud(&|| changed(&app), true, true).await
    }

    /// Revalidate the native App session and replace a missing or refused
    /// broker credential without making the user repeat browser sign-in.
    async fn sync_cloud(
        &self,
        notify: &(impl Fn() + Sync),
        refresh: bool,
        force: bool,
    ) -> Result<(), String> {
        let runtime = self.runtime()?;
        let selection = self.selection()?;
        let Some(mut account) = self.service().account.clone() else {
            return Ok(());
        };
        let rejected = runtime.credential_rejected();
        let repair = rejected || !self.service().enrolled;
        if !refresh && !repair && !account.expired() {
            return Ok(());
        }

        let client = selection.client();
        if let Err(error) = client.revalidate(&mut account).await {
            if error == auth::Error::Expired {
                return self.expire(notify, &selection, &runtime, &client).await;
            }
            if repair || force {
                self.set_service_error(notify, Some(error.message().to_string()));
            }
            return Err(error.message().to_string());
        }
        if self
            .service()
            .account
            .as_ref()
            .is_none_or(|current| current.changed(&account))
        {
            if let Err(error) = client.save(&account) {
                self.set_service_error(notify, Some(error.message().to_string()));
                return Err(error.message().to_string());
            }
            self.service().account = Some(account.clone());
            notify();
        }

        if !repair && !force {
            return Ok(());
        }
        if rejected {
            self.service().enrolled = false;
            service::remove_credential(&selection.data_dir, selection.config.environment)?;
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
                let host = service::enrollment_client(
                    selection.config.environment,
                    &selection.installation_id,
                    (*runtime.identity()).clone(),
                )?;
                let credential = match host
                    .enroll_with_bearer(account.bearer(), account.workspace())
                    .await
                {
                    Ok(credential) => credential,
                    Err(CloudError::Unauthorized) => {
                        return self.expire(notify, &selection, &runtime, &client).await;
                    }
                    Err(_) => {
                        let error = "Could not connect this Hub to Cloud. Retrying automatically."
                            .to_string();
                        self.set_service_error(notify, Some(error.clone()));
                        return Err(error);
                    }
                };
                service::save_credential(
                    &selection.data_dir,
                    selection.config.environment,
                    &credential,
                )?;
                credential
            }
        };
        let result = runtime
            .reconfigure(&selection.installation_id, Some(&credential), None)
            .await;
        self.service().enrolled = result.is_ok();
        if result.is_err() {
            service::remove_credential(&selection.data_dir, selection.config.environment)?;
        }
        self.set_service_error(notify, result.as_ref().err().cloned());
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
        let stopped = runtime
            .reconfigure(&selection.installation_id, None, None)
            .await;
        let broker = service::remove_credential(&selection.data_dir, selection.config.environment);
        let account = client.clear().map_err(|error| error.message().to_string());
        {
            let mut service = self.service();
            service.account = None;
            service.enrolled = false;
            service.error = None;
        }
        self.sign_in().view =
            SignInView::failure(SignInState::Expired, auth::Error::Expired.message());
        notify();
        stopped.and(broker).and(account)
    }

    fn set_service_error(&self, notify: &(impl Fn() + Sync), error: Option<String>) {
        let mut service = self.service();
        if service.error != error {
            service.error = error;
            drop(service);
            notify();
        }
    }

    /// Stop remote admission and release the Host lock. Local agent processes
    /// are not ours to stop.
    pub fn shutdown(&self) {
        self.cancel_cloud_sign_in();
        if let Some(runtime) = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            runtime.shutdown();
        }
    }

    /// Quit-path variant that awaits the bounded transport close before the
    /// process exits. The synchronous `shutdown` remains for non-interactive
    /// process exit and tests, where blocking on the runtime is unsafe.
    pub async fn shutdown_gracefully(&self) {
        self.cancel_cloud_sign_in();
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(runtime) = runtime {
            runtime.shutdown_gracefully().await;
        }
    }
}

fn changed(app: &AppHandle) {
    let _ = app.emit("hub-state-changed", ());
}

async fn complete_login(
    app: AppHandle,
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
                changed(&app);
                return;
            }
        };
        if let Err(error) = client.save(&account) {
            pending.view = SignInView::failure(SignInState::Error, error.message());
            changed(&app);
            return;
        }
        state.service().account = Some(account);
        pending.view = SignInView::new(SignInState::SignedIn);
    }
    changed(&app);
    if focus_on_completion {
        if let Some(window) = app.get_webview_window("settings") {
            let _ = window.set_focus();
        }
    }
    let _ = state.sync_cloud(&|| changed(&app), false, false).await;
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
pub fn initialize(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = match std::env::var_os("WHALEREIN_HUB_STATE_DIR") {
        Some(path) => std::path::PathBuf::from(path),
        None => app.path().app_data_dir()?,
    };
    create_private_directory(&data_dir)?;
    let state = app.state::<AppState>();
    let hub = match Hub::open(HubConfig::new(data_dir.join("host"))) {
        Ok(hub) => hub,
        Err(error) => {
            state.set_startup_error(format!("the Hub service could not start: {error}"));
            return Ok(());
        }
    };
    let installation_id = installation_id(&data_dir)?;
    let (config, initial, mut error) = match service::load_config(&data_dir) {
        Ok(Some(config)) => (config, false, None),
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
            )
        }
        Err(error) => (ServiceConfig::default(), false, Some(error)),
    };
    let mut selected = Selection {
        data_dir,
        installation_id,
        config,
    };
    let (mut account, mut view) = load_account(&selected);
    let mut persist = initial;
    if matches!(view.state, SignInState::Idle | SignInState::Expired) {
        match service::remove_legacy_credentials(&selected.data_dir) {
            Ok(true) => {
                selected.config.mode = Mode::Cloud;
                persist = true;
            }
            Ok(false) => (),
            Err(failure) => error = Some(failure),
        }
    }
    if persist {
        // Persist the fresh Cloud selection before opening its local-only
        // authority so a later startup cannot mistake it for legacy Standalone.
        service::save_config(&selected.data_dir, &selected.config)?;
    }
    if selected.config.mode == Mode::Standalone {
        account = None;
        view = SignInView::default();
    }
    hub.set_authority(
        AuthorityId::standalone(&selected.installation_id)?,
        ServiceMode::Standalone,
    )?;
    let identity = Arc::new(load_host_identity(&selected.data_dir)?);
    state
        .products()
        .set_dsh(register_builtin_adapters(&hub, app));
    let relay = (selected.config.mode == Mode::Standalone)
        .then(|| selected.config.relay())
        .flatten();
    let fingerprint = identity.fingerprint();
    let runtime = Runtime::start(
        hub,
        identity,
        None,
        &selected.installation_id,
        relay.as_deref(),
    );
    let runtime_error = runtime.startup_error();
    *state.service() = ServiceRuntime {
        data_dir: selected.data_dir,
        installation_id: selected.installation_id,
        host_name: Some(service::host_name()),
        fingerprint: Some(fingerprint),
        configured: selected.config,
        account,
        enrolled: false,
        error: runtime_error.or(error),
    };
    state.sign_in().view = view;
    state.set_runtime(runtime);

    let app = app.clone();
    tauri::async_runtime::spawn(async move { monitor_cloud(app).await });
    Ok(())
}

async fn monitor_cloud(app: AppHandle) {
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

/// Register the adapters shipped with this build.
///
/// Production connectors register here. No dynamic loading and no branch on a
/// product key exists outside this composition point.
fn register_builtin_adapters(
    hub: &Arc<Hub>,
    app: &tauri::AppHandle,
) -> Option<Arc<whalerein_hub_dsh::DshAdapter>> {
    let state_dir = hub.config().state_dir.clone();

    let codex = whalerein_hub_codex::CodexAdapter::new(whalerein_hub_codex::CodexAdapterConfig {
        data_root: Some(state_dir.join("codex")),
        label: "Codex".to_string(),
        ..Default::default()
    })
    .with_local_profile();
    let _ = hub.register_adapter(Arc::new(codex));

    let bundle_dir = dsh_bundle_dir(app).unwrap_or_else(|| state_dir.join("dsh-app-server"));
    if bundle_dir.exists() {
        let mut config = whalerein_hub_dsh::DshConfig::new(bundle_dir);
        config.bundle_cache = Some(state_dir.join("dsh-app-server-bundles"));
        if let Ok(dsh) = whalerein_hub_dsh::DshAdapter::new(config) {
            let dsh = Arc::new(dsh);
            let _ = hub.register_adapter(dsh.clone());
            return Some(dsh);
        }
    }
    None
}

fn installation_id(dir: &std::path::Path) -> Result<String, Box<dyn std::error::Error>> {
    let path = dir.join("installation-id");
    if let Ok(value) = std::fs::read_to_string(&path) {
        let value = value.trim();
        if !value.is_empty() {
            return Ok(value.to_string());
        }
    }
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    let value = hex::encode(bytes);
    std::fs::write(&path, format!("{value}\n"))?;
    Ok(value)
}
/// Resolve the packaged DSH App Server, an explicit override, or the
/// development checkout.
fn dsh_bundle_dir(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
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
    let development =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../packages/dsh-app-server");
    if development.join("package.json").exists() {
        return Some(development);
    }
    None
}

pub(crate) fn next_route_generation(dir: &std::path::Path) -> Result<u64, String> {
    let path = dir.join("cloud-route-generation");
    let current = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let next = current.saturating_add(1);
    create_private_directory(dir)?;
    write_private_file(&path, format!("{next}\n").as_bytes())?;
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

/// Write a private file with its final mode already in place.
///
/// The file is opened with `create_new` when absent so the mode applies before
/// any secret byte is written; an existing file is truncated only after the
/// mode is tightened. A failed `chmod` is an error, never ignored.
fn write_private_file(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    #[cfg(unix)]
    {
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
            write_private_file(&path, identity.private_key())?;
            Ok(identity)
        }
        Err(_) => Err("Host identity seed could not be read".into()),
    }
}

#[cfg(all(test, target_os = "macos"))]
#[path = "cloud_journey.rs"]
mod cloud_journey;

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
