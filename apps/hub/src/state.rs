//! Process-local Hub state owned by the tray.

use std::sync::{Arc, Mutex};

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
}

impl AppState {
    pub fn new() -> Self {
        Self {
            hub: Mutex::new(None),
            startup_error: Mutex::new(None),
            discovery: Mutex::new(Vec::new()),
            pairing: Mutex::new(None),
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
    std::fs::create_dir_all(&data_dir)?;
    let state = app.state::<AppState>();
    let hub = match Hub::open(HubConfig::new(data_dir.join("host"))) {
        Ok(hub) => hub,
        Err(error) => {
            state.set_startup_error(format!("the Hub service could not start: {error}"));
            return Ok(());
        }
    };

    if hub.authority().is_none() {
        let installation = installation_id(&data_dir)?;
        let authority = AuthorityId::standalone(&installation)
            .map_err(|error| format!("invalid installation identity: {error}"))?;
        hub.set_authority(authority, ServiceMode::Standalone)?;
    }

    register_builtin_adapters(&hub, app);
    state.set_hub(hub);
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
