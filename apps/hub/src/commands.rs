//! Typed command interface between the tray WebViews and the Host service.

use serde::Serialize;
use tauri::{Manager, State};
use whalerein_hub::{CatalogInstance, DiscoveredSource, InstallState, Rights};

use crate::service;
use crate::state::AppState;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubStatus {
    pub mode: Option<String>,
    pub authority_label: Option<String>,
    pub enrolled: bool,
    pub protocol_version: u32,
    pub version: String,
    pub available: bool,
    pub cloud_environment: Option<String>,
    pub configured_mode: Option<String>,
    pub restart_required: bool,
    pub error: Option<String>,
}

/// One agent as the remote-control switch needs it.
///
/// `id` is stable for the lifetime of a row: the catalog `public_id` once the
/// agent is registered, otherwise the discovery registration key that the
/// toggle command accepts.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SourceView {
    pub id: String,
    pub product: String,
    pub label: String,
    /// User-facing state: `ready`, `off`, `notRunning`, `needsSetup`,
    /// `needsRestart`, `unsupported` or `error`.
    pub status: String,
    /// Registry checked (sharing) flag.
    pub remote_enabled: bool,
    pub can_toggle: bool,
    /// Short next step or reason; never internal discovery vocabulary.
    pub detail: Option<String>,
    pub capabilities: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceStatus {
    Ready,
    Off,
    NotRunning,
    NeedsSetup,
    NeedsRestart,
    Unsupported,
    Error,
}

impl SourceStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Off => "off",
            Self::NotRunning => "notRunning",
            Self::NeedsSetup => "needsSetup",
            Self::NeedsRestart => "needsRestart",
            Self::Unsupported => "unsupported",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SourceState {
    status: SourceStatus,
    remote_enabled: bool,
    can_toggle: bool,
    detail: Option<&'static str>,
}

fn not_running() -> SourceState {
    SourceState {
        status: SourceStatus::NotRunning,
        remote_enabled: false,
        can_toggle: false,
        detail: Some("Start this agent first."),
    }
}

fn unsupported(detail: &'static str) -> SourceState {
    SourceState {
        status: SourceStatus::Unsupported,
        remote_enabled: false,
        can_toggle: false,
        detail: Some(detail),
    }
}

/// Status of a registered instance. The registry owns sharing state.
fn registered_state(connected: bool, remote_enabled: bool) -> SourceState {
    if connected {
        SourceState {
            status: if remote_enabled {
                SourceStatus::Ready
            } else {
                SourceStatus::Off
            },
            remote_enabled,
            can_toggle: true,
            detail: None,
        }
    } else {
        // Deliberate choice for a registered but offline agent: the row is
        // `notRunning` and the switch is enabled only while it is checked.
        // That lets the owner turn remote control off for an agent that is
        // gone (otherwise checked state would be stranded), while a switch-on
        // that could never succeed stays disabled. `remote_enabled` always
        // reports the registry value rather than what the switch allows.
        SourceState {
            status: SourceStatus::NotRunning,
            remote_enabled,
            can_toggle: remote_enabled,
            detail: Some("Start this agent first."),
        }
    }
}

/// Status of a discovered but unregistered candidate.
fn candidate_state(product: &str, install: &InstallState, live: bool) -> SourceState {
    let off = SourceState {
        status: SourceStatus::Off,
        remote_enabled: false,
        can_toggle: true,
        detail: None,
    };
    match product {
        "dsh" => match install {
            InstallState::Installed if live => off,
            InstallState::Installed => SourceState {
                status: SourceStatus::NeedsRestart,
                remote_enabled: false,
                can_toggle: false,
                detail: Some("Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough."),
            },
            // DSH discovery reports a running profile without the plugin as a
            // not-yet-attachable candidate (`live: false`), because attachment
            // requires a bridge announcement. Its presence still means the
            // profile is running, so offer setup rather than "start it".
            InstallState::InstalledWithoutPlugin => SourceState {
                status: SourceStatus::NeedsSetup,
                remote_enabled: false,
                can_toggle: true,
                detail: Some("Turn this on to install the WhaleRein plugin."),
            },
            InstallState::Unsupported => unsupported("This DSH installation is not supported."),
            InstallState::NotInstalled => unsupported("DSH is not installed on this device."),
        },
        "codex" => match install {
            InstallState::Installed if live => off,
            InstallState::Installed => not_running(),
            InstallState::NotInstalled => unsupported("Codex is not installed on this device."),
            _ => unsupported("This Codex installation is not supported."),
        },
        _ => unsupported("This agent type is not supported yet."),
    }
}

/// Build the ordered list: registered catalog rows first, then discovered
/// candidates that are not already represented by product + label.
fn build_views(discovered: &[DiscoveredSource], catalog: &[CatalogInstance]) -> Vec<SourceView> {
    let mut rows = Vec::with_capacity(catalog.len() + discovered.len());
    for instance in catalog {
        let matching = discovered.iter().find(|source| {
            source.product_key == instance.product_key && source.candidate.label == instance.label
        });
        // A connected registration whose plugin is missing cannot be trusted;
        // surface the inconsistency instead of offering a switch that lies.
        // Mirror the offline registered branch: an agent that is still checked
        // can be switched off, while an unchecked one has nothing to turn off.
        let state = match matching {
            Some(source)
                if instance.connected && source.candidate.install != InstallState::Installed =>
            {
                SourceState {
                    status: SourceStatus::Error,
                    remote_enabled: instance.checked,
                    can_toggle: instance.checked,
                    detail: Some(if instance.checked {
                        "Remote control is still on. Turn it off, or restart this agent and retry."
                    } else {
                        "This agent reported an inconsistent state. Restart it and retry."
                    }),
                }
            }
            _ => registered_state(instance.connected, instance.checked),
        };
        rows.push(SourceView {
            id: instance.public_id.clone(),
            product: instance.product_key.clone(),
            label: instance.label.clone(),
            status: state.status.as_str().to_string(),
            remote_enabled: state.remote_enabled,
            can_toggle: state.can_toggle,
            detail: state.detail.map(str::to_string),
            capabilities: instance.capabilities.clone(),
        });
    }
    for source in discovered {
        let represented = catalog.iter().any(|instance| {
            instance.product_key == source.product_key && instance.label == source.candidate.label
        });
        if represented {
            continue;
        }
        let state = candidate_state(
            &source.product_key,
            &source.candidate.install,
            source.candidate.live,
        );
        rows.push(SourceView {
            id: source.candidate.registration_key.clone(),
            product: source.product_key.clone(),
            label: source.candidate.label.clone(),
            status: state.status.as_str().to_string(),
            remote_enabled: false,
            can_toggle: state.can_toggle,
            detail: state.detail.map(str::to_string),
            capabilities: Vec::new(),
        });
    }
    rows
}

/// Find a cached discovery candidate by the registration key exposed as `id`.
fn cached_source(state: &AppState, id: &str) -> Option<DiscoveredSource> {
    let cache = state
        .discovery
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache
        .iter()
        .find(|entry| entry.source.candidate.registration_key == id)
        .map(|entry| entry.source.clone())
}

fn cache_sources(state: &AppState, discovered: &[DiscoveredSource]) {
    let mut cache = state
        .discovery
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *cache = discovered
        .iter()
        .cloned()
        .map(|source| crate::state::Discovered { source })
        .collect();
}

/// Resolve a registered instance by public id, then by product + label for a
/// source whose `id` was a discovery registration key.
fn registered_public_id(
    catalog: &[CatalogInstance],
    id: &str,
    source: Option<&DiscoveredSource>,
) -> Option<String> {
    if let Some(instance) = catalog.iter().find(|instance| instance.public_id == id) {
        return Some(instance.public_id.clone());
    }
    let source = source?;
    catalog
        .iter()
        .find(|instance| {
            instance.product_key == source.product_key && instance.label == source.candidate.label
        })
        .map(|instance| instance.public_id.clone())
}

/// Force one candidate row to `needsRestart`, adding the row when discovery no
/// longer reports the process so the owner still sees the next step.
fn mark_needs_restart(mut views: Vec<SourceView>, source: &DiscoveredSource) -> Vec<SourceView> {
    let detail =
        "Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough.";
    if let Some(view) = views
        .iter_mut()
        .find(|view| view.product == source.product_key && view.label == source.candidate.label)
    {
        view.status = SourceStatus::NeedsRestart.as_str().to_string();
        view.remote_enabled = false;
        view.can_toggle = false;
        view.detail = Some(detail.to_string());
    } else {
        views.push(SourceView {
            id: source.candidate.registration_key.clone(),
            product: source.product_key.clone(),
            label: source.candidate.label.clone(),
            status: SourceStatus::NeedsRestart.as_str().to_string(),
            remote_enabled: false,
            can_toggle: false,
            detail: Some(detail.to_string()),
            capabilities: Vec::new(),
        });
    }
    views
}

async fn source_views(state: &AppState) -> Result<Vec<SourceView>, String> {
    let hub = state.hub()?;
    let discovered = hub.discover().await.map_err(|error| error.to_string())?;
    let mut catalog = hub.owner_catalog().map_err(|error| error.to_string())?;

    // A Hub restart marks registered instances offline. If the same instance is
    // still running and its bridge is live, re-establish the verification
    // connection automatically. This is a reconnect of an already registered
    // instance, not an implicit attach of a newly discovered source.
    let mut reconnected = false;
    for instance in &catalog {
        if instance.connected {
            continue;
        }
        let Some(source) = discovered.iter().find(|source| {
            source.product_key == instance.product_key
                && source.candidate.label == instance.label
                && source.candidate.live
                && source.candidate.install == InstallState::Installed
        }) else {
            continue;
        };
        if hub.attach(source).await.is_ok() {
            reconnected = true;
        }
    }
    if reconnected {
        catalog = hub.owner_catalog().map_err(|error| error.to_string())?;
    }

    cache_sources(state, &discovered);
    Ok(build_views(&discovered, &catalog))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingView {
    pub invitation: String,
    pub fingerprint: String,
    pub expires_at_unix_ms: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingStatus {
    pub state: String,
    pub detail: Option<String>,
}

fn dsh_profile(label: &str) -> Option<String> {
    let rest = label.strip_prefix("DSH · ")?;
    let profile = rest.split(" · ").next()?.trim();
    if profile.is_empty() {
        None
    } else {
        Some(profile.to_string())
    }
}

fn mode_label(mode: whalerein_hub::ServiceMode) -> &'static str {
    match mode {
        whalerein_hub::ServiceMode::Cloud => "cloud",
        whalerein_hub::ServiceMode::Standalone => "standalone",
    }
}

#[tauri::command]
pub fn hub_status(state: State<'_, AppState>) -> HubStatus {
    let status = state.service_status();
    let settings = state.service_settings();
    HubStatus {
        mode: status.mode.map(mode_label).map(str::to_string),
        authority_label: status.authority.clone(),
        enrolled: status.enrolled,
        protocol_version: status.protocol_version,
        version: env!("CARGO_PKG_VERSION").to_string(),
        available: state.hub().is_ok(),
        cloud_environment: Some(settings.cloud_environment),
        configured_mode: Some(settings.configured_mode),
        restart_required: settings.restart_required,
        error: state.startup_error().or(settings.error),
    }
}

#[tauri::command]
pub async fn list_sources(state: State<'_, AppState>) -> Result<Vec<SourceView>, String> {
    source_views(state.inner()).await
}

#[tauri::command]
pub async fn refresh_sources(state: State<'_, AppState>) -> Result<Vec<SourceView>, String> {
    source_views(state.inner()).await
}

/// Flip one agent's remote-control switch.
///
/// Enabling installs the DSH plugin when needed, registers the live agent and
/// only then marks it checked. Disabling clears only the sharing flag; it never
/// detaches or forgets the agent. Both paths return a freshly recomputed list.
#[tauri::command]
pub async fn set_source_remote_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<Vec<SourceView>, String> {
    if enabled {
        enable_source(state.inner(), &id).await
    } else {
        disable_source(state.inner(), &id).await
    }
}

async fn enable_source(state: &AppState, id: &str) -> Result<Vec<SourceView>, String> {
    let hub = state.hub()?;
    let mut candidate = cached_source(state, id);
    let catalog = hub.owner_catalog().map_err(|error| error.to_string())?;
    let registered = catalog.iter().any(|instance| instance.public_id == id);
    if !registered && candidate.is_none() {
        return Err("This agent is not available. Refresh and try again.".to_string());
    }

    // A catalog row already passed verified registration, so its plugin is
    // installed. Only an unregistered discovery candidate can need setup.
    if !registered {
        let source = candidate
            .clone()
            .ok_or_else(|| "This agent is not available. Refresh and try again.".to_string())?;
        if source.product_key == "dsh" && source.candidate.install != InstallState::Installed {
            let profile = dsh_profile(&source.candidate.label)
                .ok_or_else(|| "The DSH profile could not be read from this agent.".to_string())?;
            let dsh = state
                .dsh()
                .ok_or_else(|| "the DSH adapter is not available in this build".to_string())?;
            let restart_required = match dsh.install_plugin(&profile).await {
                whalerein_hub_dsh::InstallOutcome::Installed { restart_required } => {
                    restart_required
                }
                whalerein_hub_dsh::InstallOutcome::AlreadyInstalled => false,
                whalerein_hub_dsh::InstallOutcome::Unsupported { detail }
                | whalerein_hub_dsh::InstallOutcome::Failed { detail } => return Err(detail),
            };
            if restart_required || !source.candidate.live {
                let views = source_views(state).await?;
                return Ok(mark_needs_restart(views, &source));
            }
            // Installing into a live profile can expose the bridge without a
            // process restart. Rediscover and continue with the fresh row.
            let discovered = hub.discover().await.map_err(|error| error.to_string())?;
            cache_sources(state, &discovered);
            match discovered
                .iter()
                .find(|entry| {
                    entry.product_key == source.product_key
                        && entry.candidate.label == source.candidate.label
                })
                .filter(|entry| entry.candidate.live)
            {
                Some(fresh) => candidate = Some(fresh.clone()),
                None => {
                    let views = build_views(&discovered, &catalog);
                    return Ok(mark_needs_restart(views, &source));
                }
            }
        }
    }

    if !registered {
        let source = candidate
            .as_ref()
            .ok_or_else(|| "This agent is not available. Refresh and try again.".to_string())?;
        let already_registered = catalog.iter().any(|instance| {
            instance.product_key == source.product_key && instance.label == source.candidate.label
        });
        if !already_registered {
            if !source.candidate.live {
                return Err("Start this agent first.".to_string());
            }
            hub.attach(source)
                .await
                .map_err(|error| error.to_string())?;
        }
    }

    let catalog = hub.owner_catalog().map_err(|error| error.to_string())?;
    let public_id = registered_public_id(&catalog, id, candidate.as_ref()).ok_or_else(|| {
        "The agent could not be registered. Start it again and retry.".to_string()
    })?;
    hub.set_checked(&public_id, true)
        .map_err(|error| error.to_string())?;
    source_views(state).await
}

async fn disable_source(state: &AppState, id: &str) -> Result<Vec<SourceView>, String> {
    let hub = state.hub()?;
    let candidate = cached_source(state, id);
    let catalog = hub.owner_catalog().map_err(|error| error.to_string())?;
    if let Some(public_id) = registered_public_id(&catalog, id, candidate.as_ref()) {
        hub.set_checked(&public_id, false)
            .map_err(|error| error.to_string())?;
    }
    // An unknown or never-registered id is already off. Recompute anyway so
    // this path is idempotent and still returns authoritative state.
    source_views(state).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DshInstallView {
    pub state: String,
    pub detail: Option<String>,
    pub restart_required: bool,
}

/// Install the bundled DSH bridge into one profile. This mutates only the
/// user's DSH profile through its own plugin manager; it never starts or stops
/// a DSH process. A running profile must be restarted by the owner afterward.
#[tauri::command]
pub async fn install_dsh_plugin(
    state: State<'_, AppState>,
    profile: String,
) -> Result<DshInstallView, String> {
    let dsh = state
        .dsh()
        .ok_or_else(|| "the DSH adapter is not available in this build".to_string())?;
    if profile.trim().is_empty() {
        return Err("a DSH profile is required".to_string());
    }
    let outcome = dsh.install_plugin(profile.trim()).await;
    match outcome {
        whalerein_hub_dsh::InstallOutcome::Installed { restart_required } => Ok(DshInstallView {
            state: "installed".to_string(),
            detail: Some("Plugin installed. Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough.".to_string()),
            restart_required,
        }),
        whalerein_hub_dsh::InstallOutcome::AlreadyInstalled => Ok(DshInstallView {
            state: "installed".to_string(),
            detail: Some("The plugin is already installed for this profile.".to_string()),
            restart_required: false,
        }),
        whalerein_hub_dsh::InstallOutcome::Unsupported { detail } => Ok(DshInstallView {
            state: "unsupported".to_string(),
            detail: Some(detail),
            restart_required: false,
        }),
        whalerein_hub_dsh::InstallOutcome::Failed { detail } => Err(detail),
    }
}

/// Low-level registry flag. Kept for diagnostics; the primary UI uses
/// [`set_source_remote_enabled`], which installs and registers as needed.
#[tauri::command]
pub fn set_checked(
    state: State<'_, AppState>,
    registration: String,
    checked: bool,
) -> Result<(), String> {
    let hub = state.hub()?;
    hub.set_checked(&registration, checked)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Low-level registration step without the install/check flow. Kept for
/// diagnostics; the primary UI uses [`set_source_remote_enabled`].
#[tauri::command]
pub async fn attach_source(state: State<'_, AppState>, registration: String) -> Result<(), String> {
    let hub = state.hub()?;
    let candidate = {
        let cache = state
            .discovery
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache
            .iter()
            .find(|entry| entry.source.candidate.registration_key == registration)
            .map(|entry| entry.source.clone())
    };
    let Some(source) = candidate else {
        // Already registered under a public id.
        return Ok(());
    };
    hub.attach(&source)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn begin_standalone_pairing(state: State<'_, AppState>) -> Result<PairingView, String> {
    if let Ok(access_url) = std::env::var("WHALEREIN_HUB_ACCESS") {
        let host_id = std::env::var("WHALEREIN_HUB_HOST_ID")
            .map_err(|_| "WHALEREIN_HUB_HOST_ID is required for Access pairing".to_string())?;
        let identity = state
            .identity()
            .ok_or_else(|| "the Host identity is unavailable".to_string())?;
        let invitation = whalerein_hub::transport::access::AccessClient::new(access_url)
            .create_pairing_invitation(&host_id, &identity)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(PairingView {
            invitation: invitation.pairing_uri,
            fingerprint: identity.fingerprint(),
            expires_at_unix_ms: Some(invitation.expires_at_unix_ms),
        });
    }
    let hub = state.hub()?;
    let status = hub.service_status();
    if status.mode != Some(whalerein_hub::ServiceMode::Standalone) {
        return Err("Standalone pairing requires Standalone mode".to_string());
    }
    let invitation = hub
        .create_pairing_invitation(Rights::FULL, std::time::Duration::from_secs(600))
        .map_err(|error| error.to_string())?;
    let value = format!(
        "whalerein://pair?invitation={}&secret={}",
        invitation.invitation_id,
        invitation.secret()
    );
    let fingerprint = status
        .authority
        .clone()
        .unwrap_or_else(|| "WhaleRein Hub".to_string());
    let view = PairingView {
        invitation: value,
        fingerprint,
        expires_at_unix_ms: Some(invitation.expires_at_unix_ms),
    };
    {
        let mut pending = state
            .pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *pending = Some(crate::state::PendingPairing { invitation });
    }
    Ok(view)
}

#[tauri::command]
pub fn cancel_standalone_pairing(state: State<'_, AppState>) -> Result<(), String> {
    let mut pending = state
        .pairing
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *pending = None;
    Ok(())
}

#[tauri::command]
pub fn pairing_status(state: State<'_, AppState>) -> PairingStatus {
    let pending = state
        .pairing
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match pending.as_ref() {
        None => PairingStatus {
            state: "idle".to_string(),
            detail: None,
        },
        Some(pending) => {
            if pending.invitation.expires_at_unix_ms <= whalerein_hub::util::now_unix_ms() {
                PairingStatus {
                    state: "expired".to_string(),
                    detail: Some("The invitation expired; create a new one.".to_string()),
                }
            } else {
                PairingStatus {
                    state: "waiting".to_string(),
                    detail: None,
                }
            }
        }
    }
}

#[tauri::command]
pub fn open_settings_window(app: tauri::AppHandle) -> Result<(), String> {
    crate::windows::open(&app, crate::windows::WindowKind::Settings)
}

#[tauri::command]
pub fn open_pairing_window(app: tauri::AppHandle) -> Result<(), String> {
    crate::windows::open(&app, crate::windows::WindowKind::Pairing)
}

#[tauri::command]
pub fn close_window(app: tauri::AppHandle, label: String) -> Result<(), String> {
    crate::windows::close(&app, &label)
}

#[tauri::command]
pub fn quit_hub(app: tauri::AppHandle, state: State<'_, AppState>) {
    state.shutdown();
    app.exit(0);
}

#[tauri::command]
pub fn service_settings(state: State<'_, AppState>) -> service::ServiceSettings {
    state.service_settings()
}

#[tauri::command]
pub fn set_service_mode(
    state: State<'_, AppState>,
    mode: String,
    cloud_environment: String,
) -> Result<service::ServiceSettings, String> {
    state.set_service_mode(&mode, &cloud_environment)
}

#[tauri::command]
pub async fn begin_cloud_enrollment(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    cloud_environment: String,
) -> Result<service::EnrollmentView, String> {
    let environment = service::CloudEnvironment::parse(&cloud_environment)?;
    let identity = state
        .identity()
        .ok_or_else(|| "the Host identity is unavailable".to_string())?;
    let (data_dir, installation_id) = state.service_location()?;
    let client = service::enrollment_client(environment, &installation_id, (*identity).clone())?;
    let intent = match client.create_intent().await {
        Ok(intent) => intent,
        Err(error) => {
            let message = error.to_string();
            state.fail_enrollment(message.clone());
            return Err(message);
        }
    };
    let generation = state.begin_enrollment(intent.clone());
    let view = state.enrollment_status();
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let outcome = async {
            let credential = service::poll_and_enroll(&client, &intent).await?;
            if handle.state::<AppState>().enrollment_generation() != generation {
                return Err("enrollment was superseded by a newer selection".to_string());
            }
            service::persist_enrollment(&data_dir, environment, &credential)
        }
        .await;
        handle
            .state::<AppState>()
            .finish_enrollment(generation, environment, outcome);
    });
    Ok(view)
}

#[tauri::command]
pub fn cloud_enrollment_status(state: State<'_, AppState>) -> service::EnrollmentView {
    state.enrollment_status()
}

#[tauri::command]
pub fn restart_hub_app(app: tauri::AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.shutdown();
    let executable = std::env::current_exe()
        .map_err(|error| format!("the Hub executable could not be located: {error}"))?;
    std::process::Command::new(executable)
        .env("WHALEREIN_HUB_OPEN_SETTINGS", "1")
        .spawn()
        .map_err(|error| format!("the Hub could not be restarted: {error}"))?;
    app.exit(0);
    Ok(())
}

#[tauri::command]
pub fn open_external_url(url: String) -> Result<(), String> {
    let url = service::validate_external_url(&url)?;
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let program = "xdg-open";
    std::process::Command::new(program)
        .arg(&url)
        .spawn()
        .map_err(|error| format!("the URL could not be opened: {error}"))?;
    Ok(())
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryView {
    pub approval_url: String,
    pub status: String,
    pub error: Option<String>,
}

static RECOVERY: std::sync::OnceLock<std::sync::Mutex<RecoveryView>> = std::sync::OnceLock::new();

fn recovery_slot() -> &'static std::sync::Mutex<RecoveryView> {
    RECOVERY.get_or_init(|| {
        std::sync::Mutex::new(RecoveryView {
            approval_url: String::new(),
            status: "idle".to_string(),
            error: None,
        })
    })
}

#[tauri::command]
pub fn cloud_recovery_status() -> RecoveryView {
    recovery_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

#[tauri::command]
pub async fn begin_cloud_recovery(state: State<'_, AppState>) -> Result<RecoveryView, String> {
    let identity = state
        .identity()
        .ok_or_else(|| "the Host identity is unavailable".to_string())?;
    let api = std::env::var("WHALEREIN_CLOUD_API")
        .map_err(|_| "WHALEREIN_CLOUD_API is required for recovery".to_string())?;
    let host_id = std::env::var("WHALEREIN_HUB_HOST_ID")
        .map_err(|_| "WHALEREIN_HUB_HOST_ID is required for recovery".to_string())?;
    let credential_path = std::env::var("WHALEREIN_CLOUD_CREDENTIAL")
        .map_err(|_| "WHALEREIN_CLOUD_CREDENTIAL is required for recovery".to_string())?;
    let client = whalerein_hub::cloud::CloudEnrollment::new(
        whalerein_hub::cloud::CloudEnrollmentConfig {
            api_origin: api,
            host_id,
            display_name: "WhaleRein Hub".to_string(),
            locale: "en".to_string(),
            service: std::env::var("WHALEREIN_CLOUD_SERVICE")
                .unwrap_or_else(|_| "official-local".to_string()),
            environment: std::env::var("WHALEREIN_CLOUD_ENVIRONMENT")
                .unwrap_or_else(|_| "local".to_string()),
            allow_loopback: true,
            ca_pem: std::env::var_os("WHALEREIN_CLOUD_CA")
                .and_then(|path| std::fs::read(path).ok()),
        },
        (*identity).clone(),
    )
    .map_err(|error| error.to_string())?;
    let intent = client
        .create_recovery_intent()
        .await
        .map_err(|error| error.to_string())?;
    let view = RecoveryView {
        approval_url: intent.approval_url.clone(),
        status: "waiting".to_string(),
        error: None,
    };
    *recovery_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = view.clone();
    tauri::async_runtime::spawn(async move {
        let outcome = async {
            let recovered = client.poll_recovery(&intent).await?;
            let credential = client.replace_credential(&recovered).await?;
            let bytes = serde_json::to_vec_pretty(&credential)
                .map_err(|error| whalerein_hub::cloud::CloudError::Invalid(error.to_string()))?;
            std::fs::write(&credential_path, bytes)
                .map_err(|error| whalerein_hub::cloud::CloudError::Invalid(error.to_string()))?;
            Ok::<(), whalerein_hub::cloud::CloudError>(())
        }
        .await;
        let mut slot = recovery_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match outcome {
            Ok(()) => slot.status = "recovered".to_string(),
            Err(error) => {
                slot.status = "failed".to_string();
                slot.error = Some(error.to_string());
            }
        }
    });
    Ok(view)
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn recovery_status_is_idle_and_shared() {
        let initial = cloud_recovery_status();
        assert!(initial.approval_url.is_empty());
        assert_eq!(initial.status, "idle");
        {
            let mut slot = recovery_slot()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.approval_url = "https://console.test/recover".into();
            slot.status = "waiting".into();
        }
        let current = cloud_recovery_status();
        assert_eq!(current.approval_url, "https://console.test/recover");
        assert_eq!(current.status, "waiting");
    }
}

#[cfg(test)]
mod source_profile_tests {
    use super::dsh_profile;

    #[test]
    fn dsh_labels_expose_the_profile_without_paths() {
        assert_eq!(dsh_profile("DSH · web · :3080").as_deref(), Some("web"));
        assert_eq!(
            dsh_profile("DSH · whalerein-debug · 1a2b3c4d").as_deref(),
            Some("whalerein-debug")
        );
        assert_eq!(dsh_profile("Codex"), None);
        assert_eq!(dsh_profile("DSH · "), None);
    }
}

#[cfg(test)]
mod source_view_tests {
    use super::*;
    use whalerein_hub::{Availability, DiscoveryCandidate, EndpointRef, StoreKind};

    fn discovered(
        product: &str,
        label: &str,
        install: InstallState,
        live: bool,
    ) -> DiscoveredSource {
        DiscoveredSource {
            product_key: product.to_string(),
            candidate: DiscoveryCandidate {
                registration_key: format!("key-{label}"),
                label: label.to_string(),
                endpoint: EndpointRef {
                    fingerprint: format!("fingerprint-{label}"),
                    descriptor: String::new(),
                },
                store: StoreKind::Isolated,
                install,
                live,
            },
        }
    }

    fn catalog_instance(
        public_id: &str,
        product: &str,
        label: &str,
        connected: bool,
        checked: bool,
    ) -> CatalogInstance {
        CatalogInstance {
            public_id: public_id.to_string(),
            product_key: product.to_string(),
            label: label.to_string(),
            availability: if connected {
                Availability::Online
            } else {
                Availability::Offline
            },
            store: StoreKind::Isolated,
            capabilities: vec!["sessions".to_string()],
            visibility_generation: 1,
            connected,
            checked,
        }
    }

    #[test]
    fn registered_status_keeps_sharing_state_and_guards_dead_agents() {
        let ready = registered_state(true, true);
        assert_eq!(ready.status, SourceStatus::Ready);
        assert!(ready.remote_enabled);
        assert!(ready.can_toggle);
        assert_eq!(ready.detail, None);

        let off = registered_state(true, false);
        assert_eq!(off.status, SourceStatus::Off);
        assert!(!off.remote_enabled);
        assert!(off.can_toggle);
        assert_eq!(off.detail, None);

        // An offline agent can still be turned off when it was on, but a
        // switch-on that could never succeed is disabled.
        let dead_checked = registered_state(false, true);
        assert_eq!(dead_checked.status, SourceStatus::NotRunning);
        assert!(dead_checked.remote_enabled);
        assert!(dead_checked.can_toggle);
        assert_eq!(dead_checked.detail, Some("Start this agent first."));

        let dead_unchecked = registered_state(false, false);
        assert_eq!(dead_unchecked.status, SourceStatus::NotRunning);
        assert!(!dead_unchecked.remote_enabled);
        assert!(!dead_unchecked.can_toggle);
        assert_eq!(dead_unchecked.detail, Some("Start this agent first."));
    }

    #[test]
    fn candidate_status_maps_every_supported_product_state() {
        let dsh_ready = candidate_state("dsh", &InstallState::Installed, true);
        assert_eq!(dsh_ready.status, SourceStatus::Off);
        assert!(dsh_ready.can_toggle);
        assert_eq!(dsh_ready.detail, None);

        let dsh_restart = candidate_state("dsh", &InstallState::Installed, false);
        assert_eq!(dsh_restart.status, SourceStatus::NeedsRestart);
        assert!(!dsh_restart.can_toggle);
        assert_eq!(
            dsh_restart.detail,
            Some("Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough.")
        );

        let dsh_setup = candidate_state("dsh", &InstallState::InstalledWithoutPlugin, true);
        assert_eq!(dsh_setup.status, SourceStatus::NeedsSetup);
        assert!(dsh_setup.can_toggle);
        assert_eq!(
            dsh_setup.detail,
            Some("Turn this on to install the WhaleRein plugin.")
        );

        let dsh_idle = candidate_state("dsh", &InstallState::InstalledWithoutPlugin, false);
        assert_eq!(dsh_idle.status, SourceStatus::NeedsSetup);
        assert!(dsh_idle.can_toggle);
        assert_eq!(
            dsh_idle.detail,
            Some("Turn this on to install the WhaleRein plugin.")
        );

        let dsh_unsupported = candidate_state("dsh", &InstallState::Unsupported, true);
        assert_eq!(dsh_unsupported.status, SourceStatus::Unsupported);
        assert!(!dsh_unsupported.can_toggle);

        assert_eq!(
            candidate_state("codex", &InstallState::Installed, true).status,
            SourceStatus::Off
        );
        assert_eq!(
            candidate_state("codex", &InstallState::Installed, false).status,
            SourceStatus::NotRunning
        );
        assert_eq!(
            candidate_state("codex", &InstallState::NotInstalled, false).status,
            SourceStatus::Unsupported
        );
        assert_eq!(
            candidate_state("other", &InstallState::Installed, true).status,
            SourceStatus::Unsupported
        );

        // Only ready / off / needsSetup may be toggled.
        assert!(dsh_idle.can_toggle);
        for state in [
            dsh_restart,
            dsh_unsupported,
            candidate_state("codex", &InstallState::Installed, false),
            candidate_state("codex", &InstallState::NotInstalled, false),
            candidate_state("other", &InstallState::Installed, true),
        ] {
            assert!(!state.can_toggle);
        }
    }

    #[test]
    fn list_rows_use_public_ids_and_hide_duplicate_candidates() {
        let label = "DSH · web · :3080";
        let catalog = vec![catalog_instance("public-dsh", "dsh", label, true, true)];
        let candidates = vec![
            discovered("dsh", label, InstallState::Installed, true),
            discovered("codex", "Codex", InstallState::Installed, true),
            discovered(
                "dsh",
                "DSH · work · :3081",
                InstallState::InstalledWithoutPlugin,
                true,
            ),
        ];

        let views = build_views(&candidates, &catalog);
        assert_eq!(views.len(), 3);

        // Catalog rows come first with the public id and registry capabilities.
        assert_eq!(views[0].id, "public-dsh");
        assert_eq!(views[0].status, "ready");
        assert!(views[0].remote_enabled);
        assert_eq!(views[0].capabilities, vec!["sessions".to_string()]);

        // Unregistered candidates expose the registration key the toggle takes.
        assert_eq!(views[1].id, "key-Codex");
        assert_eq!(views[1].product, "codex");
        assert_eq!(views[1].status, "off");
        assert!(!views[1].remote_enabled);
        assert!(views[1].can_toggle);

        assert_eq!(views[2].id, "key-DSH · work · :3081");
        assert_eq!(views[2].status, "needsSetup");
        assert!(views[2].can_toggle);
    }

    #[test]
    fn connected_registration_with_missing_plugin_is_an_error_state() {
        let label = "DSH · web · :3080";
        let candidates = vec![discovered(
            "dsh",
            label,
            InstallState::InstalledWithoutPlugin,
            true,
        )];

        // Checked: the remote switch is still on, so it must stay toggleable
        // or the owner could never turn a broken agent off.
        let checked = vec![catalog_instance("public-dsh", "dsh", label, true, true)];
        let views = build_views(&candidates, &checked);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].status, "error");
        assert!(views[0].remote_enabled);
        assert!(views[0].can_toggle);
        assert_eq!(
            views[0].detail.as_deref(),
            Some("Remote control is still on. Turn it off, or restart this agent and retry.")
        );

        // Unchecked: there is nothing to turn off, so the switch stays disabled.
        let unchecked = vec![catalog_instance("public-dsh", "dsh", label, true, false)];
        let views = build_views(&candidates, &unchecked);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].status, "error");
        assert!(!views[0].remote_enabled);
        assert!(!views[0].can_toggle);
        assert_eq!(
            views[0].detail.as_deref(),
            Some("This agent reported an inconsistent state. Restart it and retry.")
        );
    }

    #[test]
    fn restart_override_updates_or_keeps_the_row_visible() {
        let label = "DSH · web · :3080";
        let source = discovered("dsh", label, InstallState::Installed, false);

        let kept = mark_needs_restart(Vec::new(), &source);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, "key-DSH · web · :3080");
        assert_eq!(kept[0].status, "needsRestart");
        assert!(!kept[0].remote_enabled);
        assert!(!kept[0].can_toggle);
        assert_eq!(
            kept[0].detail.as_deref(),
            Some("Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough.")
        );

        let catalog = vec![catalog_instance("public-dsh", "dsh", label, true, true)];
        let updated = mark_needs_restart(build_views(&[], &catalog), &source);
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].id, "public-dsh");
        assert_eq!(updated[0].status, "needsRestart");
        assert!(!updated[0].remote_enabled);
    }

    #[test]
    fn unregistered_ids_resolve_to_nothing_so_disabling_is_idempotent() {
        let label = "DSH · web · :3080";
        let catalog = vec![catalog_instance("public-dsh", "dsh", label, true, true)];
        let source = discovered("dsh", label, InstallState::Installed, true);

        assert_eq!(
            registered_public_id(&catalog, "public-dsh", None).as_deref(),
            Some("public-dsh")
        );
        assert_eq!(
            registered_public_id(&catalog, "key-DSH · web · :3080", Some(&source)).as_deref(),
            Some("public-dsh")
        );
        // A never-registered id has no checked flag to clear, so
        // disable_source recomputes the unchanged list.
        assert_eq!(
            registered_public_id(
                &catalog,
                "unknown",
                Some(&discovered(
                    "dsh",
                    "DSH · other",
                    InstallState::Installed,
                    true
                ))
            ),
            None
        );
        assert_eq!(registered_public_id(&[], "unknown", None), None);
    }
}
