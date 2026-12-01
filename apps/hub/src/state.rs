//! Process-local Hub state owned by the tray.

use std::sync::{Arc, Mutex};

use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::mqtt::{self, MqttConfig};
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::{AuthorityId, Hub, HubConfig, PairingInvitation, ServiceMode, ServiceStatus};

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
    let hub = match Hub::open(HubConfig::new(data_dir.join("host"))) {
        Ok(hub) => hub,
        Err(error) => {
            state.set_startup_error(format!("the Hub service could not start: {error}"));
            return Ok(());
        }
    };

    let cloud = match std::env::var_os("WHALEREIN_CLOUD_CREDENTIAL") {
        Some(path) => match std::fs::read(std::path::PathBuf::from(path))
            .map_err(|error| error.to_string())
            .and_then(|bytes| {
                serde_json::from_slice::<whalerein_hub::cloud::BrokerCredential>(&bytes)
                    .map_err(|error| error.to_string())
            }) {
            Ok(credential) => Some(credential),
            Err(error) => {
                state.set_startup_error(format!("Cloud credential could not be read: {error}"));
                return Ok(());
            }
        },
        None => None,
    };
    if hub.authority().is_none() {
        let authority = match &cloud {
            Some(credential) => AuthorityId::parse(credential.authority())
                .map_err(|error| format!("invalid Cloud authority: {error}"))?,
            None => {
                let installation = installation_id(&data_dir)?;
                AuthorityId::standalone(&installation)
                    .map_err(|error| format!("invalid installation identity: {error}"))?
            }
        };
        let mode = if cloud.is_some() {
            ServiceMode::Cloud
        } else {
            ServiceMode::Standalone
        };
        hub.set_authority(authority, mode)?;
    }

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
    register_builtin_adapters(&hub, app);
    start_transport(&hub, &state, identity, cloud);
    state.set_hub(hub);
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
fn register_builtin_adapters(hub: &Arc<Hub>, app: &tauri::AppHandle) {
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
            let _ = hub.register_adapter(Arc::new(dsh));
        }
    }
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

/// Start the relay transport when this installation has been provisioned with
/// a Host identity and broker credentials.
///
/// The tray never prompts for these values: Cloud enrollment or Standalone
/// setup writes them first. Until then the Host serves local windows only.
fn start_transport(
    hub: &Arc<Hub>,
    state: &AppState,
    identity: Arc<HostIdentity>,
    cloud: Option<whalerein_hub::cloud::BrokerCredential>,
) {
    let Ok(host_id) = std::env::var("WHALEREIN_HUB_HOST_ID") else {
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
        return Ok(());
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

    #[cfg(unix)]
    #[test]
    fn hub_state_is_private_to_the_current_user() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "whalerein-hub-state-{}",
            std::process::id()
        ));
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
}
