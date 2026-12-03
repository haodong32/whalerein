//! Typed command interface between the tray WebViews and the Host service.

use std::collections::HashSet;

use serde::Serialize;
use tauri::{Manager, State};
use whalerein_hub::runtime::RuntimeSnapshot;
use whalerein_hub::{CatalogInstance, DiscoveredSource, InstallState, Rights, StoreKind};

use crate::service;
use crate::state::AppState;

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
    pub agent_id: Option<String>,
    pub profile: Option<String>,
    pub clients: u64,
    pub conflict: bool,
    /// User-facing state: `ready`, `off`, `notRunning`, `needsSetup`,
    /// `needsRestart`, `unsupported` or `error`.
    pub status: String,
    /// Registry checked (sharing) flag.
    pub remote_enabled: bool,
    pub can_toggle: bool,
    pub read_only: bool,
    /// Short next step or reason; never internal discovery vocabulary.
    pub detail: Option<String>,
    pub capabilities: Vec<String>,
    pub app_server: Option<whalerein_hub_dsh::AppServerHealth>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceStatus {
    Ready,
    Off,
    NotRunning,
    NeedsSetup,
    NeedsRestart,
    Unsupported,
    IdentityUnstable,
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
            Self::IdentityUnstable => "identityUnstable",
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
            // Profiles available to the plugin manager can be set up before
            // a process has exposed an App Server endpoint.
            InstallState::InstalledWithoutPlugin => SourceState {
                status: SourceStatus::NeedsSetup,
                remote_enabled: false,
                can_toggle: true,
                detail: Some("Set up @whalerein/dsh-app-server for this profile."),
            },
            InstallState::Unsupported => unsupported("This DSH installation is not supported."),
            InstallState::NotInstalled => unsupported("DSH is not installed on this device."),
        },
        "codex" => match install {
            InstallState::Installed if live => off,
            InstallState::Installed => not_running(),
            InstallState::NotInstalled | InstallState::Unsupported => SourceState {
                status: SourceStatus::NeedsSetup,
                remote_enabled: false,
                can_toggle: false,
                detail: Some("Install a compatible Codex App Server to set up this agent."),
            },
            _ => unsupported("This Codex installation is not supported."),
        },
        _ => unsupported("This agent type is not supported yet."),
    }
}

/// Bind owner actions to the durable profile identity when it is known.
fn source_owner_id(source: &DiscoveredSource) -> String {
    if source.product_key == "dsh" && !source.candidate.agent_key.is_empty() {
        format!("dsh-profile:{}", source.candidate.agent_key)
    } else {
        source.candidate.registration_key.clone()
    }
}

/// Show registered Agents first, then candidates for undiscovered profiles.
fn build_views(
    discovered: &[DiscoveredSource],
    catalog: &[CatalogInstance],
    agent_for_source: impl Fn(&DiscoveredSource) -> Option<String>,
) -> Vec<SourceView> {
    let linked = discovered
        .iter()
        .map(|source| (source, agent_for_source(source)))
        .collect::<Vec<_>>();
    let mut candidates = HashSet::new();
    let mut rows = Vec::with_capacity(catalog.len() + discovered.len());
    for instance in catalog {
        let matching = linked.iter().find_map(|(source, agent_id)| {
            (agent_id.as_deref() == Some(instance.public_id.as_str())).then_some(*source)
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
            agent_id: Some(instance.public_id.clone()),
            profile: Some(instance.profile.clone()),
            clients: instance.clients,
            conflict: instance.conflict,
            status: state.status.as_str().to_string(),
            remote_enabled: state.remote_enabled,
            can_toggle: state.can_toggle,
            read_only: matching.is_some_and(read_only_codex),
            detail: source_detail(&state, matching),
            capabilities: instance.capabilities.clone(),
            app_server: None,
        });
    }
    for (source, agent_id) in linked {
        let candidate = &source.candidate;
        let duplicate = !candidate.agent_key.is_empty()
            && !candidates.insert((&source.product_key, &candidate.agent_key));
        if agent_id.is_some() || duplicate {
            continue;
        }
        let state = if candidate.agent_key.is_empty() {
            SourceState {
                status: SourceStatus::IdentityUnstable,
                remote_enabled: false,
                can_toggle: false,
                detail: Some(
                    "Open the Agent with a durable profile before enabling remote control.",
                ),
            }
        } else {
            candidate_state(&source.product_key, &candidate.install, candidate.live)
        };
        rows.push(SourceView {
            id: source_owner_id(source),
            product: source.product_key.clone(),
            label: source.candidate.label.clone(),
            agent_id: None,
            profile: Some(candidate.profile.clone()),
            clients: 0,
            conflict: false,
            status: state.status.as_str().to_string(),
            remote_enabled: false,
            can_toggle: state.can_toggle,
            read_only: read_only_codex(source),
            detail: source_detail(&state, Some(source)),
            capabilities: Vec::new(),
            app_server: None,
        });
    }
    rows
}

fn source_detail(state: &SourceState, source: Option<&DiscoveredSource>) -> Option<String> {
    if state.status == SourceStatus::NotRunning && source.is_some_and(read_only_codex) {
        return Some("Select Connect Codex to set up a shared App Server.".into());
    }
    state.detail.map(str::to_string)
}

fn read_only_codex(source: &DiscoveredSource) -> bool {
    source.product_key == "codex"
        && matches!(
            source.candidate.store,
            StoreKind::Shared { opt_in: true, .. }
        )
}

/// Find a cached discovery candidate by the owner row ID.
fn cached_source(state: &AppState, id: &str) -> Option<DiscoveredSource> {
    let cache = state
        .discovery
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache
        .iter()
        .find(|entry| source_owner_id(&entry.source) == id)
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

/// Resolve a control row to a registered Agent or to the candidate's profile.
fn registered_agent_id(
    catalog: &[CatalogInstance],
    id: &str,
    candidate_agent_id: Option<String>,
) -> Option<String> {
    catalog
        .iter()
        .find(|instance| instance.public_id == id)
        .map(|instance| instance.public_id.clone())
        .or(candidate_agent_id)
}

/// Force one candidate row to `needsRestart`, adding the row when discovery no
/// longer reports the process so the owner still sees the next step.
fn mark_needs_restart(
    mut views: Vec<SourceView>,
    source: &DiscoveredSource,
    agent_id: Option<&str>,
) -> Vec<SourceView> {
    let detail =
        "Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough.";
    if let Some(view) = views
        .iter_mut()
        .find(|view| view.id == source_owner_id(source) || Some(view.id.as_str()) == agent_id)
    {
        view.status = SourceStatus::NeedsRestart.as_str().to_string();
        view.remote_enabled = false;
        view.can_toggle = false;
        view.detail = Some(detail.to_string());
    } else {
        views.push(SourceView {
            id: source_owner_id(source),
            product: source.product_key.clone(),
            label: source.candidate.label.clone(),
            agent_id: None,
            profile: None,
            clients: 0,
            conflict: false,
            status: SourceStatus::NeedsRestart.as_str().to_string(),
            remote_enabled: false,
            can_toggle: false,
            detail: Some(detail.to_string()),
            read_only: false,
            capabilities: Vec::new(),
            app_server: None,
        });
    }
    views
}

/// Control projection for the agent switches.
///
/// It carries capabilities and whether a row can be toggled, which the
/// canonical [`RuntimeSnapshot`] deliberately omits. Runtime status (cloud,
/// agent availability, channels, watches, errors, build/uptime) always comes
/// from the snapshot command instead.
async fn source_views(state: &AppState) -> Result<Vec<SourceView>, String> {
    let hub = state.hub()?;
    let discovered = hub.discover().await.map_err(|error| error.to_string())?;
    let catalog = hub.owner_catalog().map_err(|error| error.to_string())?;
    cache_sources(state, &discovered);
    let mut rows = build_views(&discovered, &catalog, |source| hub.agent_for_source(source));
    if let Some(dsh) = state.dsh() {
        for row in rows.iter_mut().filter(|row| row.product == "dsh") {
            let source = discovered.iter().find(|source| {
                source.product_key == "dsh"
                    && (source_owner_id(source) == row.id
                        || hub.agent_for_source(source).as_deref() == Some(row.id.as_str()))
            });
            if let Some(source) = source {
                row.app_server = dsh.app_server_health(&source.candidate).await;
                if let Some(app_server) = &row.app_server {
                    row.can_toggle = row.remote_enabled
                        || app_server.state == whalerein_hub_dsh::AppServerState::Ready;
                }
            }
        }
    }
    Ok(rows)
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

/// Canonical runtime status for every window.
#[tauri::command]
pub fn runtime_snapshot(state: State<'_, AppState>) -> Result<RuntimeSnapshot, String> {
    state.runtime_snapshot()
}

/// Device and pairing details are available only to the local Hub windows.
#[tauri::command]
pub fn owner_snapshot(state: State<'_, AppState>) -> Result<whalerein_hub::OwnerSnapshot, String> {
    let runtime = state.runtime()?;
    let snapshot = runtime.snapshot();
    Ok(match runtime.router() {
        Ok(router) => router.owner_snapshot(snapshot),
        Err(_) => whalerein_hub::OwnerSnapshot {
            runtime: snapshot,
            ..Default::default()
        },
    })
}

#[tauri::command]
pub fn owner_agent_incarnation(
    state: State<'_, AppState>,
    agent_id: String,
) -> Result<Option<whalerein_hub::OwnerAgentIncarnation>, String> {
    state
        .hub()?
        .owner_agent_incarnation(&agent_id)
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub fn disconnect_device(state: State<'_, AppState>, device_id: String) -> Result<(), String> {
    state.runtime()?.router()?.disconnect_device(&device_id);
    Ok(())
}

#[tauri::command]
pub fn revoke_device(state: State<'_, AppState>, device_id: String) -> Result<(), String> {
    state
        .runtime()?
        .router()?
        .revoke_device(&device_id)
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub fn decide_pairing(
    state: State<'_, AppState>,
    claim_id: String,
    approve: bool,
) -> Result<(), String> {
    state
        .runtime()?
        .router()?
        .decide_pairing(&claim_id, approve)
        .map_err(|error| error.to_string())
}

/// The loopback diagnostics endpoint. Advanced/diagnostics only: it is not part
/// of the canonical snapshot because a window never needs it to render status.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsEndpoint {
    pub endpoint: Option<String>,
}

#[tauri::command]
pub fn diagnostics_endpoint(state: State<'_, AppState>) -> Result<DiagnosticsEndpoint, String> {
    Ok(DiagnosticsEndpoint {
        endpoint: state.diagnostics_endpoint()?,
    })
}

#[tauri::command]
pub async fn list_sources(state: State<'_, AppState>) -> Result<Vec<SourceView>, String> {
    source_views(state.inner()).await
}

#[tauri::command]
pub async fn refresh_sources(state: State<'_, AppState>) -> Result<Vec<SourceView>, String> {
    source_views(state.inner()).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DshAppServerSetupView {
    sources: Vec<SourceView>,
    restart_required: bool,
}

/// Install or repair the App Server for the discovery row's exact DSH profile.
#[tauri::command]
pub async fn apply_dsh_app_server(
    state: State<'_, AppState>,
    id: String,
) -> Result<DshAppServerSetupView, String> {
    let hub = state.hub()?;
    let dsh = state.dsh().ok_or("The DSH App Server is unavailable.")?;
    let source = hub
        .discover()
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|source| {
            source.product_key == "dsh"
                && (source_owner_id(source) == id
                    || hub.agent_for_source(source).as_deref() == Some(id.as_str()))
        })
        .ok_or("This DSH profile is no longer available.")?;
    let restart_required = dsh.apply_bundled_app_server(&source.candidate).await?;
    state.wake_supervisor();
    Ok(DshAppServerSetupView {
        sources: source_views(state.inner()).await?,
        restart_required,
    })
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

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum CodexConnectionView {
    Connected {
        sources: Vec<SourceView>,
    },
    Setup {
        #[serde(flatten)]
        instructions: crate::codex_setup::Instructions,
    },
}

/// Owner-only setup action. Starting and restarting Codex stay with the
/// selected client. This command connects and shares an existing socket.
#[tauri::command]
pub async fn connect_codex(
    state: State<'_, AppState>,
    id: String,
) -> Result<CodexConnectionView, String> {
    let hub = state.hub()?;
    let discovered = hub.discover().await.map_err(|error| error.to_string())?;
    let source = discovered
        .iter()
        .find(|source| {
            read_only_codex(source)
                && (source_owner_id(source) == id
                    || hub.agent_for_source(source).as_deref() == Some(id.as_str()))
        })
        .ok_or_else(|| {
            "This Codex profile is no longer available. Refresh agents and try again.".to_owned()
        })?;
    if source.candidate.live {
        let source_id = source_owner_id(source);
        cache_sources(state.inner(), &discovered);
        return enable_source(state.inner(), &source_id)
            .await
            .map(|sources| CodexConnectionView::Connected { sources });
    }
    let profile = source
        .candidate
        .locator
        .as_deref()
        .map(std::path::PathBuf::from)
        .ok_or_else(|| "The Codex profile is unavailable.".to_owned())?;
    let socket = source
        .candidate
        .endpoint
        .descriptor
        .strip_prefix("unix:")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| "Hub needs a local App Server socket to connect Codex.".to_owned())?;
    let instructions =
        tokio::task::spawn_blocking(move || crate::codex_setup::instructions(&profile, &socket))
            .await
            .map_err(|_| "Codex setup could not be prepared.".to_owned())?;
    Ok(CodexConnectionView::Setup { instructions })
}

/// The settings window calls this only after the owner confirms the launch.
#[tauri::command]
pub async fn restart_codex_client(
    state: State<'_, AppState>,
    id: String,
    client: crate::codex_setup::Client,
) -> Result<(), String> {
    static RESTART: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _restart = RESTART
        .try_lock()
        .map_err(|_| "Codex is already being opened.")?;
    let hub = state.hub()?;
    let discovered = hub.discover().await.map_err(|error| error.to_string())?;
    let source = discovered
        .iter()
        .find(|source| {
            read_only_codex(source)
                && (source_owner_id(source) == id
                    || hub.agent_for_source(source).as_deref() == Some(id.as_str()))
        })
        .ok_or("This Codex profile is no longer available.")?;
    let profile = source
        .candidate
        .locator
        .as_deref()
        .map(std::path::PathBuf::from)
        .ok_or("The Codex profile is unavailable.")?;
    let socket = source
        .candidate
        .endpoint
        .descriptor
        .strip_prefix("unix:")
        .map(std::path::PathBuf::from)
        .ok_or("Hub needs a local App Server socket to connect Codex.")?;
    crate::codex_setup::restart(profile, socket, client).await
}

async fn enable_source(state: &AppState, id: &str) -> Result<Vec<SourceView>, String> {
    let hub = state.hub()?;
    let mut candidate = cached_source(state, id);
    let catalog = hub.owner_catalog().map_err(|error| error.to_string())?;
    if let Some(dsh) = state.dsh() {
        if candidate.is_none() {
            candidate = hub
                .discover()
                .await
                .map_err(|error| error.to_string())?
                .into_iter()
                .find(|source| hub.agent_for_source(source).as_deref() == Some(id));
        }
        if let Some(source) = candidate
            .as_ref()
            .filter(|source| source.product_key == "dsh")
        {
            if dsh
                .app_server_health(&source.candidate)
                .await
                .is_some_and(|app_server| {
                    app_server.state != whalerein_hub_dsh::AppServerState::Ready
                })
            {
                return Err(
                    "Get the DSH App Server ready before turning on remote control.".into(),
                );
            }
        }
    }
    let registered = registered_agent_id(
        &catalog,
        id,
        candidate
            .as_ref()
            .and_then(|source| hub.agent_for_source(source)),
    )
    .is_some();
    if !registered && candidate.is_none() {
        return Err("This agent is not available. Refresh and try again.".to_string());
    }

    // A catalog row already passed verified registration, so its plugin is
    // installed. Only an unregistered discovery candidate can need setup.
    if !registered {
        let source = candidate
            .clone()
            .ok_or_else(|| "This agent is not available. Refresh and try again.".to_string())?;
        if source.candidate.agent_key.is_empty() {
            return Err(
                "Open the Agent with a durable profile before enabling remote control.".into(),
            );
        }
        if source.product_key == "dsh" && source.candidate.install != InstallState::Installed {
            let dsh = state
                .dsh()
                .ok_or_else(|| "the DSH adapter is not available in this build".to_string())?;
            let restart_required = match dsh.install_candidate_plugin(&source.candidate).await {
                whalerein_hub_dsh::InstallOutcome::Installed { restart_required } => {
                    restart_required
                }
                whalerein_hub_dsh::InstallOutcome::AlreadyInstalled => false,
                whalerein_hub_dsh::InstallOutcome::Unsupported { detail }
                | whalerein_hub_dsh::InstallOutcome::Failed { detail } => return Err(detail),
            };
            if restart_required || !source.candidate.live {
                let views = source_views(state).await?;
                return Ok(mark_needs_restart(
                    views,
                    &source,
                    hub.agent_for_source(&source).as_deref(),
                ));
            }
            // Rediscover the profile before promising that it is ready.
            let discovered = hub.discover().await.map_err(|error| error.to_string())?;
            cache_sources(state, &discovered);
            match discovered
                .iter()
                .find(|entry| {
                    entry.product_key == source.product_key
                        && entry.candidate.agent_key == source.candidate.agent_key
                })
                .filter(|entry| entry.candidate.live)
            {
                Some(fresh) => candidate = Some(fresh.clone()),
                None => {
                    let views =
                        build_views(&discovered, &catalog, |source| hub.agent_for_source(source));
                    return Ok(mark_needs_restart(
                        views,
                        &source,
                        hub.agent_for_source(&source).as_deref(),
                    ));
                }
            }
        }
    }

    if let Some(source) = candidate.as_ref() {
        let existing = hub.agent_for_source(source);
        let needs_attach = existing
            .as_ref()
            .is_none_or(|id| !hub.has_source_incarnation(id, source));
        if needs_attach {
            if !source.candidate.live {
                return Err("Connect this agent before enabling sharing.".into());
            }
            hub.attach(source)
                .await
                .map_err(|error| error.to_string())?;
        }
    }

    let catalog = hub.owner_catalog().map_err(|error| error.to_string())?;
    let public_id = registered_agent_id(
        &catalog,
        id,
        candidate
            .as_ref()
            .and_then(|source| hub.agent_for_source(source)),
    )
    .ok_or_else(|| "The agent could not be registered. Start it again and retry.".to_string())?;
    hub.set_checked(&public_id, true)
        .map_err(|error| error.to_string())?;
    state.wake_supervisor();
    source_views(state).await
}

async fn disable_source(state: &AppState, id: &str) -> Result<Vec<SourceView>, String> {
    let hub = state.hub()?;
    let candidate = cached_source(state, id);
    let catalog = hub.owner_catalog().map_err(|error| error.to_string())?;
    if let Some(public_id) = registered_agent_id(
        &catalog,
        id,
        candidate
            .as_ref()
            .and_then(|source| hub.agent_for_source(source)),
    ) {
        hub.set_checked(&public_id, false)
            .map_err(|error| error.to_string())?;
    }
    // An unknown or never-registered id is already off. Recompute anyway so
    // this path is idempotent and still returns authoritative state.
    state.wake_supervisor();
    source_views(state).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DshInstallView {
    pub state: String,
    pub detail: Option<String>,
    pub restart_required: bool,
}

/// Install the bundled DSH App Server into one profile. This mutates only the
/// user's DSH profile through its own plugin manager; it never starts or stops
/// a DSH process. A running profile must be restarted by the owner afterward.
#[tauri::command]
pub async fn install_dsh_app_server(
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
            detail: Some(
                if restart_required {
                    "DSH App Server installed. Quit and reopen this DSH profile to finish setup."
                } else {
                    "DSH App Server installed. Open this profile to connect it."
                }
                .to_string(),
            ),
            restart_required,
        }),
        whalerein_hub_dsh::InstallOutcome::AlreadyInstalled => Ok(DshInstallView {
            state: "installed".to_string(),
            detail: Some("DSH App Server is already installed for this profile.".to_string()),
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
    let hub = state.hub()?;
    let status = hub.service_status();
    if status.mode != Some(whalerein_hub::ServiceMode::Standalone) {
        return Err("Standalone pairing requires Standalone mode".to_string());
    }
    if let Ok(access_url) = std::env::var("WHALEREIN_HUB_ACCESS") {
        state.runtime()?.router()?;
        let host_id = std::env::var("WHALEREIN_HUB_HOST_ID")
            .map_err(|_| "WHALEREIN_HUB_HOST_ID is required for Access pairing".to_string())?;
        let identity = state
            .identity()
            .ok_or_else(|| "the Host identity is unavailable".to_string())?;
        let invitation = whalerein_hub::transport::access::AccessClient::new(access_url)
            .create_pairing_invitation(&host_id, &identity)
            .await
            .map_err(|error| error.to_string())?;
        let mut pending = state
            .pairing_expiry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *pending = Some(invitation.expires_at_unix_ms);
        return Ok(PairingView {
            invitation: invitation.pairing_uri,
            fingerprint: identity.fingerprint(),
            expires_at_unix_ms: Some(invitation.expires_at_unix_ms),
        });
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
            .pairing_expiry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *pending = Some(invitation.expires_at_unix_ms);
    }
    Ok(view)
}

#[tauri::command]
pub fn cancel_standalone_pairing(state: State<'_, AppState>) -> Result<(), String> {
    let mut pending = state
        .pairing_expiry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *pending = None;
    Ok(())
}

#[tauri::command]
pub fn pairing_status(state: State<'_, AppState>) -> PairingStatus {
    let pending = state
        .pairing_expiry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match pending.as_ref() {
        None => PairingStatus {
            state: "idle".to_string(),
            detail: None,
        },
        Some(expires_at) => {
            if *expires_at <= whalerein_hub::util::now_unix_ms() {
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
    let issuer = std::env::var("WHALEREIN_CLOUD_ISSUER")
        .map_err(|_| "WHALEREIN_CLOUD_ISSUER is required for recovery".to_string())?;
    let client = whalerein_hub::cloud::CloudEnrollment::new(
        whalerein_hub::cloud::CloudEnrollmentConfig {
            api_origin: api,
            issuer,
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
mod source_profile_tests {}

#[cfg(test)]
mod source_view_tests {
    use super::*;
    use whalerein_hub::{AgentCandidate, Availability, EndpointRef, StoreKind};

    fn discovered(
        product: &str,
        label: &str,
        install: InstallState,
        live: bool,
    ) -> DiscoveredSource {
        DiscoveredSource {
            product_key: product.to_string(),
            can_start: false,
            candidate: AgentCandidate {
                product: product.to_string(),
                agent_key: format!("key-{label}"),
                profile: label.to_string(),
                locator: None,
                display_hint: label.to_string(),
                instance_id: None,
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
            profile: "web".into(),
            conflict: false,
            sessions: 1,
            clients: 1,
            last_seen_unix_ms: 42,
            current_instance_id: connected.then(|| "instance-1".into()),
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
            Some("Set up @whalerein/dsh-app-server for this profile.")
        );

        let dsh_idle = candidate_state("dsh", &InstallState::InstalledWithoutPlugin, false);
        assert_eq!(dsh_idle.status, SourceStatus::NeedsSetup);
        assert!(dsh_idle.can_toggle);
        assert_eq!(
            dsh_idle.detail,
            Some("Set up @whalerein/dsh-app-server for this profile.")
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
            SourceStatus::NeedsSetup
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

    fn fixture_agent(source: &DiscoveredSource) -> Option<String> {
        (source.candidate.agent_key == "key-DSH · web · :3080").then(|| "public-dsh".into())
    }

    #[test]
    fn a_dormant_codex_cannot_be_started_by_the_owner() {
        let mut source = discovered("codex", "Codex", InstallState::Installed, false);
        assert!(!build_views(&[source.clone()], &[], |_| None)[0].can_toggle);
        source.can_start = true;
        let views = build_views(&[source], &[], |_| None);
        assert!(!views[0].can_toggle);
        assert_eq!(views[0].status, "notRunning");
        assert!(!views[0].remote_enabled);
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

        let views = build_views(&candidates, &catalog, fixture_agent);
        assert_eq!(views.len(), 3);

        // Catalog rows come first with the public id and registry capabilities.
        assert_eq!(views[0].id, "public-dsh");
        assert_eq!(views[0].status, "ready");
        assert!(views[0].remote_enabled);
        assert_eq!(views[0].capabilities, vec!["sessions".to_string()]);

        // DSH uses its profile key; the Codex control keeps its registration key.
        assert_eq!(views[1].id, "key-Codex");
        assert_eq!(views[1].product, "codex");
        assert_eq!(views[1].status, "off");
        assert!(!views[1].remote_enabled);
        assert!(views[1].can_toggle);

        assert_eq!(views[2].id, source_owner_id(&candidates[2]));
        let mut with_live_endpoint = candidates[2].clone();
        with_live_endpoint.candidate.registration_key = "dsh-app-server-registration".into();
        assert_eq!(views[2].id, source_owner_id(&with_live_endpoint));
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
        let views = build_views(&candidates, &checked, fixture_agent);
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
        let views = build_views(&candidates, &unchecked, fixture_agent);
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

        let kept = mark_needs_restart(Vec::new(), &source, None);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, "dsh-profile:key-DSH · web · :3080");
        assert_eq!(kept[0].status, "needsRestart");
        assert!(!kept[0].remote_enabled);
        assert!(!kept[0].can_toggle);
        assert_eq!(
            kept[0].detail.as_deref(),
            Some("Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough.")
        );

        let catalog = vec![catalog_instance("public-dsh", "dsh", label, true, true)];
        let updated = mark_needs_restart(
            build_views(&[], &catalog, fixture_agent),
            &source,
            Some("public-dsh"),
        );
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
            registered_agent_id(&catalog, "public-dsh", None).as_deref(),
            Some("public-dsh")
        );
        assert_eq!(
            registered_agent_id(&catalog, &source_owner_id(&source), fixture_agent(&source))
                .as_deref(),
            Some("public-dsh")
        );
        // A never-registered id has no checked flag to clear, so
        // disable_source recomputes the unchanged list.
        assert_eq!(
            registered_agent_id(
                &catalog,
                "unknown",
                fixture_agent(&discovered(
                    "dsh",
                    "DSH · other",
                    InstallState::Installed,
                    true
                ))
            ),
            None
        );
        assert_eq!(registered_agent_id(&[], "unknown", None), None);
    }
}
