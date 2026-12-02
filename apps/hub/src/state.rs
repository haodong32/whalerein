//! Process-local Hub state owned by the tray.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::mqtt::{self, MqttConfig};
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::{AuthorityId, Hub, HubConfig, PairingInvitation, ServiceMode, ServiceStatus};

use crate::service::{
    self, CloudEnvironment, EnrollmentState, Mode, ServiceConfig, ServiceRuntime,
};

/// One source the tray has discovered, cached so the UI can attach it later.
pub struct Discovered {
    pub source: whalerein_hub::DiscoveredSource,
}

/// Pending Standalone invitation shown in the pairing window.
pub struct PendingPairing {
    pub invitation: PairingInvitation,
}

/// Shared tray state. The Hub is absent only when startup failed; the error is
/// kept so the UI can explain the failure instead of crashing.
pub struct AppState {
    hub: Mutex<Option<Arc<Hub>>>,
    startup_error: Mutex<Option<String>>,
    pub(crate) discovery: Mutex<Vec<Discovered>>,
    pub(crate) pairing: Mutex<Option<PendingPairing>>,
    transport_shutdown: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    identity: Mutex<Option<Arc<HostIdentity>>>,
    service: Mutex<ServiceRuntime>,
    enrollment: Mutex<EnrollmentState>,
    enrollment_generation: AtomicU64,
    dsh: Mutex<Option<Arc<whalerein_hub_dsh::DshAdapter>>>,
    supervisor_stop: Mutex<Option<watch::Sender<bool>>>,
    supervisor_wake: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            hub: Mutex::new(None),
            startup_error: Mutex::new(None),
            discovery: Mutex::new(Vec::new()),
            pairing: Mutex::new(None),
            transport_shutdown: Mutex::new(None),
            identity: Mutex::new(None),
            service: Mutex::new(ServiceRuntime::default()),
            enrollment: Mutex::new(EnrollmentState::default()),
            enrollment_generation: AtomicU64::new(0),
            dsh: Mutex::new(None),
            supervisor_stop: Mutex::new(None),
            supervisor_wake: Mutex::new(None),
        }
    }

    pub fn hub(&self) -> Result<Arc<Hub>, String> {
        self.hub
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

    pub fn identity(&self) -> Option<Arc<HostIdentity>> {
        self.identity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_supervisor(&self, stop: watch::Sender<bool>, wake: Arc<tokio::sync::Notify>) {
        *self
            .supervisor_stop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(stop);
        *self
            .supervisor_wake
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(wake);
    }

    pub fn wake_supervisor(&self) {
        if let Some(wake) = self
            .supervisor_wake
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
        {
            wake.notify_one();
        }
    }

    pub fn set_dsh(&self, dsh: Option<Arc<whalerein_hub_dsh::DshAdapter>>) {
        *self
            .dsh
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = dsh;
    }

    pub fn dsh(&self) -> Option<Arc<whalerein_hub_dsh::DshAdapter>> {
        self.dsh
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_hub(&self, hub: Arc<Hub>) {
        *self
            .hub
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(hub);
    }

    pub fn set_startup_error(&self, error: impl Into<String>) {
        *self
            .startup_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error.into());
    }

    pub fn startup_error(&self) -> Option<String> {
        self.startup_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn service_status(&self) -> ServiceStatus {
        match self.hub() {
            Ok(hub) => hub.service_status(),
            Err(_) => ServiceStatus {
                mode: None,
                authority: None,
                enrolled: false,
                protocol_version: whalerein_hub::CURRENT_PROTOCOL_VERSION,
            },
        }
    }

    pub fn service_settings(&self) -> service::ServiceSettings {
        self.service
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .settings()
    }

    pub fn set_service_runtime(&self, runtime: ServiceRuntime) {
        *self
            .service
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = runtime;
    }

    /// Data directory and installation identity used for Cloud enrollment.
    /// Both are only available after `initialize`.
    pub fn service_location(&self) -> Result<(std::path::PathBuf, String), String> {
        let service = self
            .service
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if service.installation_id.is_empty() {
            return Err("the Hub service is not initialized".to_string());
        }
        Ok((service.data_dir.clone(), service.installation_id.clone()))
    }

    /// Persist a mode/environment selection. The running Hub is deliberately
    /// not restarted in process; the tray exposes a restart command instead.
    pub fn set_service_mode(
        &self,
        mode: &str,
        cloud_environment: &str,
    ) -> Result<service::ServiceSettings, String> {
        let mode = Mode::parse(mode)?;
        let environment = CloudEnvironment::parse(cloud_environment)?;
        let configured = ServiceConfig { mode, environment };
        let mut runtime = self
            .service
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if runtime.installation_id.is_empty() {
            return Err("the Hub service is not initialized".to_string());
        }
        service::save_config(&runtime.data_dir, &configured)?;

        // A pending enrollment belongs to the previous selection.
        self.enrollment_generation.fetch_add(1, Ordering::SeqCst);
        *self
            .enrollment
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = EnrollmentState::default();

        runtime.configured = configured;
        runtime.restart_required = true;
        runtime.error = None;
        if mode == Mode::Standalone {
            runtime.enrolled = false;
        } else {
            match service::read_credential(&runtime.data_dir, environment) {
                Ok(Some(_)) => runtime.enrolled = true,
                Ok(None) => {
                    runtime.enrolled = false;
                    runtime.error = Some(service::missing_credential_message(environment));
                }
                Err(error) => {
                    runtime.enrolled = false;
                    runtime.error = Some(error);
                }
            }
        }
        Ok(runtime.settings())
    }

    /// Record the approval intent and return the generation that owns it.
    pub fn begin_enrollment(&self, intent: whalerein_hub::cloud::EnrollmentIntent) -> u64 {
        let generation = self
            .enrollment_generation
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        self.enrollment
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .begin(intent);
        generation
    }

    /// Record a failure that happened before a background poll was spawned.
    pub fn fail_enrollment(&self, error: String) {
        self.enrollment_generation.fetch_add(1, Ordering::SeqCst);
        let mut enrollment = self
            .enrollment
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *enrollment = EnrollmentState::default();
        enrollment.fail(error);
    }

    /// Apply a background enrollment outcome only when it still owns the
    /// current generation. A selection change or a newer enrollment wins.
    pub fn finish_enrollment(
        &self,
        generation: u64,
        environment: CloudEnvironment,
        outcome: Result<(), String>,
    ) {
        if self.enrollment_generation.load(Ordering::SeqCst) != generation {
            return;
        }
        let mut runtime = self
            .service
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut enrollment = self
            .enrollment
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match outcome {
            Ok(()) => {
                runtime.configured = ServiceConfig {
                    mode: Mode::Cloud,
                    environment,
                };
                runtime.enrolled = true;
                runtime.restart_required = true;
                runtime.error = None;
                enrollment.approve();
            }
            Err(error) => enrollment.fail(error),
        }
    }

    pub fn enrollment_status(&self) -> service::EnrollmentView {
        self.enrollment
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .view()
    }

    /// Generation that currently owns enrollment persistence.
    pub fn enrollment_generation(&self) -> u64 {
        self.enrollment_generation.load(Ordering::SeqCst)
    }

    /// Stop remote admission and release the Host lock. Local agent processes
    /// are not ours to stop.
    pub fn shutdown(&self) {
        if let Some(sender) = self
            .transport_shutdown
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = sender.send(true);
        }
        if let Some(stop) = self
            .supervisor_stop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = stop.send(true);
        }
        if let Some(hub) = self
            .hub
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            hub.close();
        }
    }
}

/// Open the Hub in its own state namespace and select a service authority.
///
/// A fresh installation starts in Standalone mode with a locally generated
/// installation identity. Cloud configuration replaces the authority through
/// the service setup flow; it never reuses another authority's sharing set.
pub fn initialize(app: &tauri::AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    use tauri::Manager;

    let data_dir = match std::env::var_os("WHALEREIN_HUB_STATE_DIR") {
        Some(path) => std::path::PathBuf::from(path),
        None => app.path().app_data_dir()?,
    };
    create_private_directory(&data_dir)?;
    let state = app.state::<AppState>();

    let installation = match installation_id(&data_dir) {
        Ok(value) => value,
        Err(error) => {
            state.set_startup_error(format!(
                "the Hub installation identity could not be stored: {error}"
            ));
            return Ok(());
        }
    };

    let env_credential_present = std::env::var_os(service::CREDENTIAL_ENV).is_some();
    let (mut configured, explicit, mut service_error) = match service::load_config(&data_dir) {
        Ok(Some(config)) => (config, true, None),
        Ok(None) => (
            ServiceConfig {
                mode: if env_credential_present {
                    Mode::Cloud
                } else {
                    Mode::Standalone
                },
                environment: CloudEnvironment::Production,
            },
            false,
            None,
        ),
        Err(error) => (ServiceConfig::default(), false, Some(error)),
    };

    let hub = match Hub::open(HubConfig::new(data_dir.join("host"))) {
        Ok(hub) => hub,
        Err(error) => {
            state.set_startup_error(format!("the Hub service could not start: {error}"));
            state.set_service_runtime(ServiceRuntime {
                data_dir: data_dir.clone(),
                installation_id: installation.clone(),
                active_mode: Mode::Standalone,
                configured,
                enrolled: false,
                restart_required: false,
                error: service_error,
            });
            return Ok(());
        }
    };

    // A missing selection file keeps the historical behavior: an explicit
    // credential selects Cloud production, an already persisted authority is
    // honored, and anything else starts Standalone.
    let existing = hub.authority();
    let legacy_selection = !explicit && !env_credential_present && existing.is_some();
    let mut cloud = None;
    let mut active_mode = Mode::Standalone;
    let mut enrolled = false;

    if legacy_selection {
        if let Some(binding) = &existing {
            configured.mode = match binding.mode {
                ServiceMode::Cloud => Mode::Cloud,
                ServiceMode::Standalone => Mode::Standalone,
            };
            active_mode = configured.mode;
            enrolled = active_mode == Mode::Cloud;
        }
    } else if configured.mode == Mode::Cloud {
        match service::read_credential(&data_dir, configured.environment) {
            Ok(Some(credential)) => {
                cloud = Some(credential);
                active_mode = Mode::Cloud;
                enrolled = true;
            }
            Ok(None) => {
                service_error = Some(service::missing_credential_message(configured.environment));
            }
            Err(error) => service_error = Some(error),
        }
    }

    if !legacy_selection {
        let authority = if active_mode == Mode::Cloud {
            match cloud
                .as_ref()
                .map(|credential| AuthorityId::parse(credential.authority()))
            {
                Some(Ok(authority)) => Some((authority, ServiceMode::Cloud)),
                Some(Err(error)) => {
                    service_error = Some(format!("Cloud credential authority is invalid: {error}"));
                    cloud = None;
                    active_mode = Mode::Standalone;
                    enrolled = false;
                    Some((
                        AuthorityId::standalone(&installation)
                            .map_err(|error| format!("invalid installation identity: {error}"))?,
                        ServiceMode::Standalone,
                    ))
                }
                None => None,
            }
        } else {
            Some((
                AuthorityId::standalone(&installation)
                    .map_err(|error| format!("invalid installation identity: {error}"))?,
                ServiceMode::Standalone,
            ))
        };
        if let Some((authority, mode)) = authority {
            if let Err(error) = hub.set_authority(authority, mode) {
                service_error = Some(format!(
                    "the Hub service mode could not be selected: {error}"
                ));
            }
        }
    }

    state.set_service_runtime(ServiceRuntime {
        data_dir: data_dir.clone(),
        installation_id: installation.clone(),
        active_mode,
        configured,
        enrolled,
        restart_required: false,
        error: service_error,
    });

    let identity = match load_host_identity(&data_dir) {
        Ok(identity) => Arc::new(identity),
        Err(error) => {
            state.set_startup_error(error);
            return Ok(());
        }
    };
    *state
        .identity
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&identity));
    state.set_dsh(register_builtin_adapters(&hub, app));
    start_transport(&hub, &state, identity, cloud, &installation);
    let supervisor_hub = Arc::clone(&hub);
    state.set_hub(hub);
    crate::supervisor::start(supervisor_hub, &state);
    if std::env::var_os("WHALEREIN_HUB_OPEN_SETTINGS").is_some() {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            if let Err(error) = crate::windows::open(&app, crate::windows::WindowKind::Settings) {
                eprintln!("open settings failed: {error}");
            }
        });
    }
    Ok(())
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
    });
    let _ = hub.register_adapter(Arc::new(codex));

    let hub_id = hub
        .service_status()
        .authority
        .unwrap_or_else(|| "local".to_string());
    let bundle_dir = dsh_bundle_dir(app).unwrap_or_else(|| state_dir.join("dsh-plugin"));
    if bundle_dir.exists() {
        if let Ok(dsh) = whalerein_hub_dsh::DshAdapter::new(whalerein_hub_dsh::DshConfig::new(
            hub_id, bundle_dir,
        )) {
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
/// Locate the bundled thin DSH plugin: packaged resource first, then the
/// development checkout, then an explicit override.
fn dsh_bundle_dir(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    use tauri::Manager;
    if let Ok(path) = app
        .path()
        .resolve("dsh-plugin", tauri::path::BaseDirectory::Resource)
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
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../host/adapters/dsh/plugin");
    if development.join("package.json").exists() {
        return Some(development);
    }
    None
}

/// Resolve the MQTT Host id: an explicit environment override wins, otherwise
/// the installation id used by Cloud enrollment is the Host id.
fn resolve_host_id(env_host_id: Option<String>, installation_id: &str) -> Option<String> {
    env_host_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let installation = installation_id.trim();
            (!installation.is_empty()).then(|| installation.to_string())
        })
}

/// Start the relay transport when this installation has been provisioned with
/// a Host identity and broker credentials.
///
/// The tray never prompts for these values: Cloud enrollment or Standalone
/// setup writes them first. The Host id is the explicit environment override
/// when present, otherwise the installation id used by Cloud enrollment.
/// Until transport is provisioned, the Host serves local windows only.
fn start_transport(
    hub: &Arc<Hub>,
    state: &AppState,
    identity: Arc<HostIdentity>,
    cloud: Option<whalerein_hub::cloud::BrokerCredential>,
    installation_id: &str,
) {
    let Some(host_id) =
        resolve_host_id(std::env::var("WHALEREIN_HUB_HOST_ID").ok(), installation_id)
    else {
        return;
    };
    let (host, port, username, password, access, secure) = match &cloud {
        Some(credential) => {
            let (secure, rest) = if let Some(rest) = credential.mqtt_url.strip_prefix("mqtts://") {
                (true, rest)
            } else if let Some(rest) = credential.mqtt_url.strip_prefix("mqtt://") {
                (false, rest)
            } else {
                state.set_startup_error("Cloud MQTT URL must be mqtt:// or mqtts://");
                return;
            };
            let authority = rest.trim_end_matches('/');
            let (host, port) = match authority.rsplit_once(':') {
                Some((host, port)) => match port.parse::<u16>() {
                    Ok(port) => (host.to_string(), port),
                    Err(_) => {
                        state.set_startup_error("Cloud MQTT port is invalid");
                        return;
                    }
                },
                None => (authority.to_string(), if secure { 8883 } else { 1883 }),
            };
            (
                host,
                port,
                credential.username.clone(),
                credential.password.clone(),
                Some(credential.access_origin.clone()),
                secure,
            )
        }
        None => {
            let Ok(broker) = std::env::var("WHALEREIN_HUB_MQTT") else {
                return;
            };
            let Some((host, port)) = broker.rsplit_once(':') else {
                state.set_startup_error("WHALEREIN_HUB_MQTT must be host:port");
                return;
            };
            let Ok(port) = port.parse::<u16>() else {
                state.set_startup_error("WHALEREIN_HUB_MQTT port is invalid");
                return;
            };
            (
                host.to_string(),
                port,
                std::env::var("WHALEREIN_HUB_MQTT_USER")
                    .unwrap_or_else(|_| format!("host:{host_id}")),
                std::env::var("WHALEREIN_HUB_MQTT_PASSWORD").unwrap_or_default(),
                std::env::var("WHALEREIN_HUB_ACCESS").ok(),
                false,
            )
        }
    };
    let router = HostRouter::new(Arc::clone(hub), &host_id, (*identity).clone());
    if let Some(credential) = &cloud {
        let Some(authority_key) = credential.authority_verification_key() else {
            state.set_startup_error("Cloud enrollment did not contain a valid authority key");
            return;
        };
        router.set_authority_public_key(authority_key);
        let generation = match next_route_generation(&hub.config().state_dir) {
            Ok(generation) => generation,
            Err(error) => {
                state.set_startup_error(format!("Cloud route generation failed: {error}"));
                return;
            }
        };
        router.set_cloud_route(whalerein_hub::transport::router::CloudRoute {
            service: credential.service.clone(),
            environment: credential.environment.clone(),
            node_id: credential.node_id.clone(),
            incarnation: credential.incarnation.clone(),
            generation,
        });
    }
    if let Some(url) = access {
        router.set_access(whalerein_hub::transport::access::AccessClient::new(url));
    }
    let config = MqttConfig {
        host,
        port,
        client_id: format!("whalerein-host-{host_id}"),
        username,
        password,
        keep_alive: std::time::Duration::from_secs(30),
        tls: std::env::var("WHALEREIN_HUB_MQTT_CA")
            .ok()
            .and_then(|path| {
                std::fs::read(path).ok().map(|ca| {
                    if secure {
                        whalerein_hub::transport::mqtt::tls_with_ca_alpn(
                            ca,
                            Some(vec![b"mqtt".to_vec()]),
                        )
                    } else {
                        whalerein_hub::transport::mqtt::tls_with_ca(ca)
                    }
                })
            }),
    };
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    tauri::async_runtime::spawn(async move {
        if let Err(error) = mqtt::run(router, config, receiver).await {
            eprintln!("Host transport stopped: {error}");
        }
    });
    *state
        .transport_shutdown
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(shutdown);
}

fn next_route_generation(dir: &std::path::Path) -> Result<u64, String> {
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
    let path = data_dir.join("host-noise-key");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let bytes =
            hex::decode(text.trim()).map_err(|_| "stored Host key is invalid".to_string())?;
        let key: [u8; 32] = bytes
            .try_into()
            .map_err(|_| "stored Host key has the wrong length".to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .map_err(|_| "stored Host key permissions could not be secured".to_string())?;
        }
        return HostIdentity::from_private(key)
            .map_err(|_| "stored Host key is unusable".to_string());
    }
    let identity = HostIdentity::generate();
    let private = identity_private(&identity);
    write_private_file(&path, format!("{}\n", hex::encode(private)).as_bytes())
        .map_err(|_| "Host key could not be stored".to_string())?;
    Ok(identity)
}

fn identity_private(identity: &HostIdentity) -> &[u8; 32] {
    identity.private_key()
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::{create_private_directory, write_private_file};
    use super::{service, AppState};
    use crate::service::{CloudEnvironment, Mode, ServiceConfig, ServiceRuntime};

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

        let secret = dir.join("host-noise-key");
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

    #[test]
    fn transport_host_id_falls_back_to_installation_id() {
        use super::resolve_host_id;

        assert_eq!(
            resolve_host_id(Some("env-host".to_string()), "installation-host"),
            Some("env-host".to_string())
        );
        assert_eq!(
            resolve_host_id(Some(" env-host ".to_string()), "installation-host"),
            Some("env-host".to_string())
        );
        assert_eq!(
            resolve_host_id(Some("   ".to_string()), "installation-host"),
            Some("installation-host".to_string())
        );
        assert_eq!(
            resolve_host_id(None, "installation-host"),
            Some("installation-host".to_string())
        );
        assert_eq!(resolve_host_id(None, "   "), None);
    }

    #[test]
    fn service_selection_is_persisted_and_requires_restart() {
        let dir = std::env::temp_dir().join(format!(
            "whalerein-hub-service-selection-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = AppState::new();
        state.set_service_runtime(ServiceRuntime {
            data_dir: dir.clone(),
            installation_id: "installation-test".to_string(),
            active_mode: Mode::Standalone,
            configured: ServiceConfig::default(),
            enrolled: false,
            restart_required: false,
            error: None,
        });

        let settings = state.set_service_mode("cloud", "staging").unwrap();
        assert_eq!(settings.mode, "standalone");
        assert_eq!(settings.configured_mode, "cloud");
        assert_eq!(settings.cloud_environment, "staging");
        assert!(settings.restart_required);
        assert_eq!(
            service::load_config(&dir).unwrap(),
            Some(ServiceConfig {
                mode: Mode::Cloud,
                environment: CloudEnvironment::Staging,
            })
        );

        assert!(state.set_service_mode("server", "staging").is_err());
        assert!(state.set_service_mode("cloud", "qa").is_err());
        assert_eq!(
            service::load_config(&dir).unwrap().unwrap().environment,
            CloudEnvironment::Staging
        );

        let standalone = state.set_service_mode("standalone", "production").unwrap();
        assert!(!standalone.enrolled);
        assert!(standalone.restart_required);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
