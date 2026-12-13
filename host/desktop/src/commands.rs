//! Typed command interface between the tray WebViews and the Host service.

use std::collections::{BTreeMap, HashSet};

use serde::Serialize;
use tauri::{Emitter, State};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use whalerein_hub::runtime::RuntimeSnapshot;
use whalerein_hub::{CatalogInstance, DiscoveredSource, HubError, InstallState, Rights};

use crate::products::{ProductRegistry, SetupPreparation};
use crate::service;
use crate::state::AppState;

/// A display-safe failure crossing the native command boundary.
#[derive(Debug, Serialize)]
pub struct CommandError {
    pub code: &'static str,
    pub message: String,
}

impl From<HubError> for CommandError {
    fn from(error: HubError) -> Self {
        use HubError::*;

        let (code, safe_message) = match &error {
            StateLocked | Busy => ("busy", None),
            Closed | NoAuthority | Offline | InstanceUnavailable => ("unavailable", None),
            Unauthorized | RightDenied | UnclassifiedOperation | ScopeDenied => ("forbidden", None),
            Revoked => ("revoked", None),
            RecoveryRequired | PairingRequired | InvitationInvalid => ("pairing_required", None),
            ProtocolMismatch { .. } | UnsupportedSchema => ("version_incompatible", None),
            OperationConflict(_)
            | AgentConflict
            | StaleTarget
            | ApprovalGuardMismatch
            | AlreadyDecided => ("conflict", None),
            InstanceNotFound | SessionNotFound | AttachmentNotFound | ApprovalNotFound
            | QuestionNotFound => ("not_found", None),
            Unsupported => ("unsupported", None),
            Expired => ("expired", None),
            AuthorityModeMismatch
            | NotChecked
            | IdentityUnstable
            | SelectionRequired
            | InvalidRequest(_)
            | ValueError(_)
            | AttachmentRejected(_) => ("invalid_argument", None),
            Store(error) if error.is_busy() => {
                ("busy", Some("The Hub database is busy. Try again."))
            }
            SourceResponseTooLarge => ("payload_too_large", None),
            SourceUnauthorized => ("forbidden", None),
            Store(_) | Io(_) | Adapter(_) => {
                ("internal", Some("The Hub could not complete the request."))
            }
        };
        Self {
            code,
            message: safe_message.map_or_else(|| error.to_string(), str::to_owned),
        }
    }
}

impl From<String> for CommandError {
    fn from(message: String) -> Self {
        Self {
            code: "operation_failed",
            message,
        }
    }
}

impl From<&str> for CommandError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl From<CommandError> for String {
    fn from(error: CommandError) -> Self {
        error.message
    }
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
pub(crate) enum SourceStatus {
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
pub(crate) struct SourceState {
    pub(crate) status: SourceStatus,
    pub(crate) remote_enabled: bool,
    pub(crate) can_toggle: bool,
    pub(crate) detail: Option<&'static str>,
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

fn default_products() -> &'static ProductRegistry {
    static PRODUCTS: std::sync::OnceLock<ProductRegistry> = std::sync::OnceLock::new();
    PRODUCTS.get_or_init(ProductRegistry::new)
}

pub(crate) fn source_setup_menu(product: &str) -> (&'static str, &'static str) {
    default_products()
        .get(product)
        .map_or(("share", "Install plugin…"), |extension| {
            extension.setup_menu()
        })
}

/// Status of a discovered but unregistered candidate.
#[cfg(test)]
fn candidate_state(product: &str, install: &InstallState, live: bool) -> SourceState {
    default_products().candidate_state(product, install, live)
}

/// Bind owner actions to the durable profile identity when it is known.
fn source_owner_id(source: &DiscoveredSource) -> String {
    default_products().owner_row_id(source)
}

/// Show registered Agents first, then candidates for undiscovered profiles.
#[cfg(test)]
fn build_views(
    discovered: &[DiscoveredSource],
    catalog: &[CatalogInstance],
    agent_for_source: impl Fn(&DiscoveredSource) -> Option<String>,
) -> Vec<SourceView> {
    build_views_with(default_products(), discovered, catalog, agent_for_source)
}

fn build_views_with(
    products: &ProductRegistry,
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
        let matching = linked
            .iter()
            .filter_map(|(source, agent_id)| {
                (agent_id.as_deref() == Some(instance.public_id.as_str())).then_some(*source)
            })
            .min_by_key(|source| !source.candidate.live);
        // DSH discovers its live endpoint directly. Reflect a missing endpoint
        // while the supervisor is still reconciling the stored registration.
        let observed = !products.requires_live_discovery(&instance.product_key)
            || matching.is_some_and(|source| source.candidate.live);
        let connected = instance.connected && observed;
        // A connected registration whose plugin is missing cannot be trusted;
        // surface the inconsistency instead of offering a switch that lies.
        // Mirror the offline registered branch: an agent that is still checked
        // can be switched off, while an unchecked one has nothing to turn off.
        let state = match matching {
            Some(source) if connected && source.candidate.install != InstallState::Installed => {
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
            _ => registered_state(connected, instance.checked),
        };
        rows.push(SourceView {
            id: instance.public_id.clone(),
            product: instance.product_key.clone(),
            label: instance.label.clone(),
            agent_id: Some(instance.public_id.clone()),
            profile: Some(instance.profile.clone()),
            clients: instance.clients,
            conflict: instance.conflict && observed,
            status: state.status.as_str().to_string(),
            remote_enabled: state.remote_enabled,
            can_toggle: state.can_toggle,
            read_only: matching.is_some_and(|source| products.is_read_only(source)),
            detail: products.detail_for(&state, matching),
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
            products.candidate_state(&source.product_key, &candidate.install, candidate.live)
        };
        rows.push(SourceView {
            id: products.owner_row_id(source),
            product: source.product_key.clone(),
            label: source.candidate.label.clone(),
            agent_id: None,
            profile: Some(candidate.profile.clone()),
            clients: 0,
            conflict: false,
            status: state.status.as_str().to_string(),
            remote_enabled: false,
            can_toggle: state.can_toggle,
            read_only: products.is_read_only(source),
            detail: products.detail_for(&state, Some(source)),
            capabilities: Vec::new(),
            app_server: None,
        });
    }
    rows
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
    let products = default_products();
    let detail = products.restart_detail(&source.product_key);
    let owner_id = products.owner_row_id(source);
    if let Some(view) = views
        .iter_mut()
        .find(|view| view.id == owner_id || Some(view.id.as_str()) == agent_id)
    {
        view.status = SourceStatus::NeedsRestart.as_str().to_string();
        view.remote_enabled = false;
        view.can_toggle = false;
        view.detail = Some(detail.to_string());
    } else {
        views.push(SourceView {
            id: owner_id,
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
/// canonical [`RuntimeSnapshot`] deliberately omits. Discovery-backed products
/// use the latest local scan for presence while the runtime reconciles catalog
/// availability. Cloud, channels, watches, errors and uptime come from the
/// runtime snapshot.
pub(crate) async fn source_views(state: &AppState) -> Result<Vec<SourceView>, CommandError> {
    let hub = state.hub()?;
    let products = state.products();
    let discovered = hub.discover().await?;
    let catalog = hub.owner_catalog()?;
    cache_sources(state, &discovered);
    let mut rows = build_views_with(products, &discovered, &catalog, |source| {
        hub.agent_for_source(source)
    });
    let mut batches = BTreeMap::<&str, Vec<_>>::new();
    for row in &mut rows {
        let source = discovered.iter().find(|source| {
            source.product_key == row.product
                && (products.owner_row_id(source) == row.id
                    || hub.agent_for_source(source).as_deref() == Some(row.id.as_str()))
        });
        if let Some(source) = source {
            batches
                .entry(source.product_key.as_str())
                .or_default()
                .push((source, row));
        }
    }
    for (product, mut batch) in batches {
        if let Some(ext) = products.get(product) {
            ext.enrich_rows(&mut batch).await;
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
pub fn runtime_snapshot(state: State<'_, AppState>) -> Result<RuntimeSnapshot, CommandError> {
    state.runtime_snapshot().map_err(CommandError::from)
}

/// Device and pairing details are available only to the local Hub windows.
#[tauri::command]
pub fn owner_snapshot(
    state: State<'_, AppState>,
) -> Result<whalerein_hub::OwnerSnapshot, CommandError> {
    state.owner_view()
}

impl AppState {
    pub(crate) fn owner_view(&self) -> Result<whalerein_hub::OwnerSnapshot, CommandError> {
        let runtime = self.runtime()?;
        let snapshot = runtime.snapshot();
        Ok(match runtime.router() {
            Ok(router) => router.owner_snapshot(snapshot),
            Err(_) => whalerein_hub::OwnerSnapshot {
                runtime: snapshot,
                ..Default::default()
            },
        })
    }
}

#[tauri::command]
pub fn owner_agent_incarnation(
    state: State<'_, AppState>,
    agent_id: String,
) -> Result<Option<whalerein_hub::OwnerAgentIncarnation>, CommandError> {
    state
        .hub()?
        .owner_agent_incarnation(&agent_id)
        .map_err(CommandError::from)
}

impl AppState {
    pub(crate) fn disconnect_owner_device(&self, device_id: &str) -> Result<(), CommandError> {
        self.runtime()?.router()?.disconnect_device(device_id);
        Ok(())
    }

    pub(crate) fn revoke_owner_device(&self, device_id: &str) -> Result<(), CommandError> {
        self.runtime()?
            .router()?
            .revoke_device(device_id)
            .map_err(CommandError::from)
    }

    pub(crate) fn decide_owner_pairing(
        &self,
        claim_id: &str,
        approve: bool,
    ) -> Result<(), CommandError> {
        self.runtime()?
            .router()?
            .decide_pairing(claim_id, approve)
            .map_err(CommandError::from)
    }

    pub(crate) async fn toggle_owner_agent(
        &self,
        id: &str,
        enabled: bool,
    ) -> Result<Vec<SourceView>, CommandError> {
        if enabled {
            enable_source(self, id).await
        } else {
            disable_source(self, id).await
        }
    }
}

pub(crate) fn notify_changed<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let _ = app.emit("hub-state-changed", ());
}

#[tauri::command]
pub fn disconnect_device<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    device_id: String,
) -> Result<(), CommandError> {
    state.disconnect_owner_device(&device_id)?;
    notify_changed(&app);
    Ok(())
}

#[tauri::command]
pub fn revoke_device<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    device_id: String,
) -> Result<(), CommandError> {
    state.revoke_owner_device(&device_id)?;
    notify_changed(&app);
    Ok(())
}

#[tauri::command]
pub fn decide_pairing<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    claim_id: String,
    approve: bool,
) -> Result<(), CommandError> {
    state.decide_owner_pairing(&claim_id, approve)?;
    notify_changed(&app);
    Ok(())
}

/// The loopback diagnostics endpoint. Advanced/diagnostics only: it is not part
/// of the canonical snapshot because a window never needs it to render status.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsEndpoint {
    pub endpoint: Option<String>,
}

#[tauri::command]
pub fn diagnostics_endpoint(
    state: State<'_, AppState>,
) -> Result<DiagnosticsEndpoint, CommandError> {
    Ok(DiagnosticsEndpoint {
        endpoint: state.diagnostics_endpoint()?,
    })
}

const DIAGNOSTICS_FILE_NAME: &str = "whalerein-hub-diagnostics.json";

/// Render the diagnostics document the save dialog writes.
fn diagnostics_document(state: &AppState) -> Result<Vec<u8>, CommandError> {
    let snapshot = state.runtime_snapshot()?;
    serde_json::to_vec_pretty(&snapshot)
        .map_err(|_| "Could not prepare Hub diagnostics.".to_string().into())
}

/// Persist a prepared diagnostics document.
fn save_diagnostics(path: &std::path::Path, bytes: &[u8]) -> Result<(), CommandError> {
    std::fs::write(path, bytes).map_err(|_| "Could not save Hub diagnostics.".to_string().into())
}

#[tauri::command]
pub async fn export_diagnostics<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    window: tauri::WebviewWindow<R>,
    state: State<'_, AppState>,
) -> Result<bool, CommandError> {
    let (send, receive) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_parent(&window)
        .set_file_name(DIAGNOSTICS_FILE_NAME)
        .add_filter("JSON", &["json"])
        .save_file(move |file| {
            let _ = send.send(file);
        });
    let file = receive
        .await
        .map_err(|_| "Could not open the save dialog.".to_string())?;
    let Some(file) = file else { return Ok(false) };
    let path = file
        .into_path()
        .map_err(|_| "Choose a local file.".to_string())?;
    let bytes = diagnostics_document(state.inner())?;
    save_diagnostics(&path, &bytes)?;
    Ok(true)
}

fn logs_directory(state: &AppState) -> Result<std::path::PathBuf, CommandError> {
    let directory = state.hub()?.config().state_dir.join("logs");
    if !directory.is_dir() {
        return Err("The Hub logs folder is unavailable.".into());
    }
    Ok(directory)
}

#[tauri::command]
pub fn open_logs_folder(state: State<'_, AppState>) -> Result<(), CommandError> {
    let directory = logs_directory(state.inner())?;
    open_with_system(directory.as_os_str()).map_err(CommandError::from)
}

#[tauri::command]
pub async fn list_sources(state: State<'_, AppState>) -> Result<Vec<SourceView>, CommandError> {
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
) -> Result<DshAppServerSetupView, CommandError> {
    let hub = state.hub()?;
    let dsh = state
        .products()
        .dsh()
        .ok_or("The DSH App Server is unavailable.")?;
    let source = dsh_source(&hub, hub.discover().await?, &id)
        .ok_or("This DSH profile is no longer available.")?;
    let restart_required = dsh.apply_bundled_app_server(&source.candidate).await?;
    state.wake_supervisor();
    Ok(DshAppServerSetupView {
        sources: source_views(state.inner()).await?,
        restart_required,
    })
}

/// Find the discovered DSH profile a setup action targets.
fn dsh_source(
    hub: &whalerein_hub::Hub,
    discovered: Vec<DiscoveredSource>,
    id: &str,
) -> Option<DiscoveredSource> {
    discovered.into_iter().find(|source| {
        source.product_key == "dsh"
            && (source_owner_id(source) == id
                || hub.agent_for_source(source).as_deref() == Some(id))
    })
}

/// Find the discovered Codex profile a connection action targets.
fn codex_source(
    products: &ProductRegistry,
    hub: &whalerein_hub::Hub,
    discovered: &[DiscoveredSource],
    id: &str,
) -> Option<DiscoveredSource> {
    discovered
        .iter()
        .find(|source| {
            source.product_key == "codex"
                && products.is_read_only(source)
                && (source_owner_id(source) == id
                    || hub.agent_for_source(source).as_deref() == Some(id))
        })
        .cloned()
}

/// Flip one agent's remote-control switch.
///
/// Enabling installs the DSH plugin when needed, registers the live agent and
/// only then marks it checked. Disabling clears only the sharing flag; it never
/// detaches or forgets the agent. Both paths return a freshly recomputed list.
#[tauri::command]
pub async fn set_source_remote_enabled<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<Vec<SourceView>, CommandError> {
    let result = state.toggle_owner_agent(&id, enabled).await;
    notify_changed(&app);
    result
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
) -> Result<CodexConnectionView, CommandError> {
    let hub = state.hub()?;
    let discovered = hub.discover().await?;
    let source = codex_source(state.products(), &hub, &discovered, &id).ok_or_else(|| {
        "This Codex profile is no longer available. Refresh agents and try again.".to_owned()
    })?;
    if source.candidate.live {
        let source_id = source_owner_id(&source);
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
) -> Result<(), CommandError> {
    static RESTART: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _restart = RESTART
        .try_lock()
        .map_err(|_| "Codex is already being opened.")?;
    let hub = state.hub()?;
    let discovered = hub.discover().await?;
    let source = codex_source(state.products(), &hub, &discovered, &id)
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
    crate::codex_setup::restart(profile, socket, client)
        .await
        .map_err(CommandError::from)
}

async fn enable_source(state: &AppState, id: &str) -> Result<Vec<SourceView>, CommandError> {
    let hub = state.hub()?;
    let products = state.products();
    let mut candidate = cached_source(state, id);
    let catalog = hub.owner_catalog()?;
    if candidate.is_none() {
        candidate = hub.discover().await?.into_iter().find(|source| {
            hub.agent_for_source(source).as_deref() == Some(id) || source_owner_id(source) == id
        });
    }
    if let Some(source) = candidate.as_ref() {
        if let Some(ext) = products.get(&source.product_key) {
            ext.check_ready_to_enable(source).await?;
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

    // A catalog row already passed verified registration, so its plugin is
    // installed. Only an unregistered discovery candidate can need setup.
    if !registered {
        let source = candidate
            .as_ref()
            .ok_or_else(|| "This agent is not available. Refresh and try again.".to_string())?;
        if source.candidate.agent_key.is_empty() {
            return Err(
                "Open the Agent with a durable profile before enabling remote control.".into(),
            );
        }
        if let Some(ext) = products.get(&source.product_key) {
            match ext.prepare_for_enable(source).await {
                SetupPreparation::Ready => {}
                SetupPreparation::Failed(detail) => return Err(detail.into()),
                SetupPreparation::NeedsRestart => {
                    let views = source_views(state).await?;
                    return Ok(mark_needs_restart(
                        views,
                        source,
                        hub.agent_for_source(source).as_deref(),
                    ));
                }
                SetupPreparation::Rediscover => {
                    // Rediscover the profile before promising that it is ready.
                    let discovered = hub.discover().await?;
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
                                build_views_with(products, &discovered, &catalog, |source| {
                                    hub.agent_for_source(source)
                                });
                            return Ok(mark_needs_restart(
                                views,
                                source,
                                hub.agent_for_source(source).as_deref(),
                            ));
                        }
                    }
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
            hub.attach(source).await?;
        }
    }

    let catalog = hub.owner_catalog()?;
    let public_id = registered_agent_id(
        &catalog,
        id,
        candidate
            .as_ref()
            .and_then(|source| hub.agent_for_source(source)),
    )
    .ok_or_else(|| "The agent could not be registered. Start it again and retry.".to_string())?;
    hub.set_checked(&public_id, true)?;
    state.wake_supervisor();
    source_views(state).await
}

async fn disable_source(state: &AppState, id: &str) -> Result<Vec<SourceView>, CommandError> {
    let hub = state.hub()?;
    let candidate = cached_source(state, id);
    let catalog = hub.owner_catalog()?;
    if let Some(public_id) = registered_agent_id(
        &catalog,
        id,
        candidate
            .as_ref()
            .and_then(|source| hub.agent_for_source(source)),
    ) {
        hub.set_checked(&public_id, false)?;
    }
    // An unknown or never-registered id is already off. Recompute anyway so
    // this path is idempotent and still returns authoritative state.
    state.wake_supervisor();
    source_views(state).await
}

#[tauri::command]
pub async fn begin_standalone_pairing<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<PairingView, CommandError> {
    let access = std::env::var("WHALEREIN_HUB_ACCESS")
        .ok()
        .map(|url| (url, std::env::var("WHALEREIN_HUB_HOST_ID").ok()));
    begin_pairing(app, state, access).await
}

async fn begin_pairing<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    access: Option<(String, Option<String>)>,
) -> Result<PairingView, CommandError> {
    let hub = state.hub()?;
    if !state.is_standalone_mode() {
        return Err("Standalone pairing requires Standalone mode".into());
    }
    if let Some((access_url, host_id)) = access {
        let runtime = state.runtime()?;
        runtime.router()?;
        let host_id = crate::runtime::resolve_host_id(host_id, &runtime.installation_id())
            .ok_or_else(|| "WHALEREIN_HUB_HOST_ID is required for Access pairing".to_string())?;
        let identity = state
            .identity()
            .ok_or_else(|| "the Host identity is unavailable".to_string())?;
        let invitation = whalerein_hub::transport::access::AccessClient::new(access_url)
            .create_pairing_invitation(&host_id, &identity)
            .await
            .map_err(|_| CommandError {
                code: "unavailable",
                message: "Access could not create the pairing invitation.".into(),
            })?;
        replace_pending_pairing(
            &state,
            Some(crate::state::PendingPairing {
                expires_at_unix_ms: invitation.expires_at_unix_ms,
                local_invitation_id: None,
            }),
        );
        notify_changed(&app);
        return Ok(PairingView {
            invitation: invitation.pairing_uri,
            fingerprint: identity.fingerprint(),
            expires_at_unix_ms: Some(invitation.expires_at_unix_ms),
        });
    }
    let invitation =
        hub.create_pairing_invitation(Rights::FULL, std::time::Duration::from_secs(600))?;
    let value = format!(
        "whalerein://pair?invitation={}&secret={}",
        invitation.invitation_id,
        invitation.secret()
    );
    let fingerprint = state
        .identity()
        .ok_or_else(|| "the Host identity is unavailable".to_string())?
        .fingerprint();
    let view = PairingView {
        invitation: value,
        fingerprint,
        expires_at_unix_ms: Some(invitation.expires_at_unix_ms),
    };
    replace_pending_pairing(
        &state,
        Some(crate::state::PendingPairing {
            expires_at_unix_ms: invitation.expires_at_unix_ms,
            local_invitation_id: Some(invitation.invitation_id),
        }),
    );
    notify_changed(&app);
    Ok(view)
}

fn replace_pending_pairing(state: &AppState, next: Option<crate::state::PendingPairing>) {
    let previous = {
        let mut pending = state
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::replace(&mut *pending, next)
    };
    if let Some(invitation_id) = previous.and_then(|pending| pending.local_invitation_id) {
        if let Ok(hub) = state.hub() {
            let _ = hub.cancel_pairing_invitation(&invitation_id);
        }
    }
}

#[tauri::command]
pub fn cancel_standalone_pairing<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<(), CommandError> {
    replace_pending_pairing(&state, None);
    notify_changed(&app);
    Ok(())
}

#[tauri::command]
pub fn pairing_status(state: State<'_, AppState>) -> PairingStatus {
    let pending = state
        .pending_pairing
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match pending.as_ref().map(|entry| entry.expires_at_unix_ms) {
        None => PairingStatus {
            state: "idle".to_string(),
            detail: None,
        },
        Some(expires_at) => {
            if expires_at <= whalerein_hub::util::now_unix_ms() {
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
pub fn open_pairing_window<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
) -> Result<(), CommandError> {
    crate::windows::open(&app, crate::windows::WindowKind::Pairing).map_err(CommandError::from)
}

#[tauri::command]
pub fn close_window<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    label: String,
) -> Result<(), CommandError> {
    crate::windows::close(&app, &label).map_err(CommandError::from)
}

#[tauri::command]
pub async fn quit_hub<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<(), CommandError> {
    quit_hub_with(app.clone(), state, |app| app.exit(0)).await
}

/// Shared quit path with an injectable process-exit step so the bounded
/// shutdown can be tested without tearing down the test runtime.
async fn quit_hub_with<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    exit: impl FnOnce(&tauri::AppHandle<R>),
) -> Result<(), CommandError> {
    let count = state
        .owner_view()
        .map(|owner| owner.clients.len())
        .unwrap_or_default();
    if let Some((title, message)) = quit_confirmation(count) {
        if !confirm(&app, title.into(), message).await? {
            return Ok(());
        }
    }
    state.shutdown_gracefully().await;
    exit(&app);
    Ok(())
}

/// Prompt text for an interactive quit, or `None` when no device is attached.
fn quit_confirmation(connected_devices: usize) -> Option<(&'static str, String)> {
    (connected_devices > 0).then(|| {
        (
            "Quit WhaleRein Hub?",
            device_impact(
                "Agent sharing will stop until Hub starts again.",
                connected_devices,
            ),
        )
    })
}

#[tauri::command]
pub fn service_settings(state: State<'_, AppState>) -> service::ServiceSettings {
    state.service_settings()
}

#[tauri::command]
pub async fn switch_service_mode<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    mode: String,
    cloud_environment: String,
) -> Result<service::ServiceSettings, CommandError> {
    state
        .switch_service_mode(app, &mode, &cloud_environment)
        .await
        .map_err(CommandError::from)
}

#[tauri::command]
pub async fn set_standalone_relay<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    address: String,
) -> Result<service::ServiceSettings, CommandError> {
    state.set_standalone_relay(app, &address).await?;
    Ok(state.service_settings())
}

#[tauri::command]
pub async fn begin_cloud_sign_in<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<service::SignInView, CommandError> {
    state.begin_cloud_sign_in(app, true).await?;
    Ok(state.sign_in_status())
}

#[tauri::command]
pub fn cancel_cloud_sign_in<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> service::SignInView {
    state.cancel_cloud_sign_in();
    notify_changed(&app);
    state.sign_in_status()
}

#[tauri::command]
pub fn sign_in_status(state: State<'_, AppState>) -> service::SignInView {
    state.sign_in_status()
}

#[tauri::command]
pub async fn sign_out_cloud<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<(), CommandError> {
    if let Some((message, title)) = sign_out_notice(state.sign_out_cloud(app.clone()).await?) {
        app.dialog()
            .message(message)
            .title(title)
            .kind(MessageDialogKind::Warning)
            .show(|_| {});
    }
    Ok(())
}

/// Warning shown when the local sign-out could not be confirmed remotely.
fn sign_out_notice(remote_disabled: bool) -> Option<(&'static str, &'static str)> {
    (!remote_disabled).then_some((
        "You signed out on this computer. WhaleRein Cloud could not confirm that the Host was disabled.",
        "Cloud Host status",
    ))
}

#[tauri::command]
pub async fn retry_cloud<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<(), CommandError> {
    state.retry_cloud(app).await.map_err(CommandError::from)
}

#[tauri::command]
pub fn open_advanced_window<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
) -> Result<(), CommandError> {
    crate::windows::open(&app, crate::windows::WindowKind::Advanced).map_err(CommandError::from)
}

pub(crate) fn device_impact(message: &str, count: usize) -> String {
    match count {
        0 => message.into(),
        1 => format!("{message}\n\n1 connected device will be disconnected."),
        _ => format!("{message}\n\n{count} connected devices will be disconnected."),
    }
}

pub(crate) async fn confirm<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    title: String,
    message: String,
) -> Result<bool, String> {
    confirm_dialog(app, None, title, message).await
}

async fn confirm_dialog<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    parent: Option<&tauri::WebviewWindow<R>>,
    title: String,
    message: String,
) -> Result<bool, String> {
    let (send, receive) = tokio::sync::oneshot::channel();
    let dialog = app
        .dialog()
        .message(message)
        .title(title)
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancel);
    let dialog = if let Some(window) = parent {
        dialog.parent(window)
    } else {
        dialog
    };
    dialog.show(move |accepted| {
        let _ = send.send(accepted);
    });
    receive
        .await
        .map_err(|_| "The confirmation could not be shown.".to_string())
}

#[tauri::command]
pub async fn confirm_native<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    window: tauri::WebviewWindow<R>,
    title: String,
    message: String,
) -> Result<bool, CommandError> {
    confirm_dialog(&app, Some(&window), title, message)
        .await
        .map_err(CommandError::from)
}

#[tauri::command]
pub fn open_external_url(url: String) -> Result<(), CommandError> {
    let url = service::validate_external_url(&url)?;
    open_with_system(std::ffi::OsStr::new(&url)).map_err(CommandError::from)
}

fn open_with_system(target: &std::ffi::OsStr) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let program = "xdg-open";
    std::process::Command::new(program)
        .arg(target)
        .spawn()
        .map_err(|_| "The system could not open the requested item.".to_string())?;
    Ok(())
}

#[cfg(test)]
mod source_view_tests {
    use super::*;
    use whalerein_hub::{AgentCandidate, Availability, EndpointRef, StoreKind};

    #[test]
    fn native_command_errors_keep_a_code_and_a_display_safe_message() {
        let offline = CommandError::from(HubError::Offline);
        assert_eq!(
            serde_json::to_value(offline).unwrap(),
            serde_json::json!({"code":"unavailable","message":"Agent is offline"})
        );
        let corrupt = HubError::Store(whalerein_hub::StoreError::Corrupt("private details".into()));
        let command = CommandError::from(corrupt);
        assert_eq!(command.code, "internal");
        assert_eq!(command.message, "The Hub could not complete the request.");
    }

    pub(super) fn discovered(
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

    pub(super) fn catalog_instance(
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
            Some(
                "Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough."
            )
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
    fn dsh_exit_updates_owner_rows_on_the_first_discovery() {
        let label = "DSH · web · :3080";
        let catalog = vec![catalog_instance("public-dsh", "dsh", label, true, true)];
        let offline = discovered("dsh", label, InstallState::Installed, false);

        for candidates in [Vec::new(), vec![offline]] {
            let rows = build_views(&candidates, &catalog, fixture_agent);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].status, "notRunning");
            assert!(rows[0].remote_enabled);
            assert!(rows[0].can_toggle);
        }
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
            Some(
                "Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough."
            )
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

#[cfg(test)]
mod command_tests {
    use super::source_view_tests::{catalog_instance, discovered};
    use super::*;
    use std::sync::Arc;

    use crate::service::Mode;
    use crate::test_support::{start_runtime_without_authority, MockApp};
    use tauri::Manager;
    use whalerein_hub::synthetic::{SyntheticAdapter, SyntheticInstanceSpec};
    use whalerein_hub::StoreKind;

    fn synthetic_hub(state: &AppState) -> Arc<whalerein_hub::Hub> {
        let hub = state.hub().expect("hub");
        hub.register_adapter(Arc::new(SyntheticAdapter::new(vec![
            SyntheticInstanceSpec::new(
                "synthetic-registration",
                "Synthetic · web",
                "synthetic-fingerprint",
                StoreKind::Isolated,
            ),
        ])))
        .expect("adapter registration");
        hub
    }

    #[test]
    fn every_hub_failure_maps_to_a_display_safe_code() {
        use whalerein_hub::{StoreError, ValueError};
        let cases: Vec<(HubError, &str)> = vec![
            (HubError::StateLocked, "busy"),
            (HubError::Busy, "busy"),
            (HubError::Closed, "unavailable"),
            (HubError::NoAuthority, "unavailable"),
            (HubError::Offline, "unavailable"),
            (HubError::InstanceUnavailable, "unavailable"),
            (HubError::Unauthorized, "forbidden"),
            (HubError::RightDenied, "forbidden"),
            (HubError::UnclassifiedOperation, "forbidden"),
            (HubError::ScopeDenied, "forbidden"),
            (HubError::Revoked, "revoked"),
            (HubError::RecoveryRequired, "pairing_required"),
            (HubError::PairingRequired, "pairing_required"),
            (HubError::InvitationInvalid, "pairing_required"),
            (
                HubError::ProtocolMismatch {
                    offered: 1,
                    expected: 2,
                },
                "version_incompatible",
            ),
            (HubError::UnsupportedSchema, "version_incompatible"),
            (
                HubError::OperationConflict("request".to_string()),
                "conflict",
            ),
            (HubError::AgentConflict, "conflict"),
            (HubError::StaleTarget, "conflict"),
            (HubError::ApprovalGuardMismatch, "conflict"),
            (HubError::AlreadyDecided, "conflict"),
            (HubError::InstanceNotFound, "not_found"),
            (HubError::SessionNotFound, "not_found"),
            (HubError::AttachmentNotFound, "not_found"),
            (HubError::ApprovalNotFound, "not_found"),
            (HubError::QuestionNotFound, "not_found"),
            (HubError::Unsupported, "unsupported"),
            (HubError::Expired, "expired"),
            (HubError::AuthorityModeMismatch, "invalid_argument"),
            (HubError::NotChecked, "invalid_argument"),
            (HubError::IdentityUnstable, "invalid_argument"),
            (HubError::SelectionRequired, "invalid_argument"),
            (
                HubError::InvalidRequest("request".to_string()),
                "invalid_argument",
            ),
            (
                HubError::ValueError(ValueError::new("value")),
                "invalid_argument",
            ),
            (
                HubError::AttachmentRejected("rejected".to_string()),
                "invalid_argument",
            ),
            (
                HubError::Store(StoreError::Corrupt("private details".to_string())),
                "internal",
            ),
            (HubError::Adapter("private details".to_string()), "internal"),
            (
                HubError::Io(std::io::Error::other("private details")),
                "internal",
            ),
            (HubError::SourceResponseTooLarge, "payload_too_large"),
            (HubError::SourceUnauthorized, "forbidden"),
        ];
        for (error, code) in cases {
            let view = CommandError::from(error);
            assert_eq!(view.code, code, "{}", view.message);
            assert!(!view.message.is_empty());
        }
        let busy = CommandError::from(HubError::Store(StoreError::Corrupt("private".into())));
        assert_eq!(busy.message, "The Hub could not complete the request.");
        assert_eq!(
            CommandError::from("plain failure".to_string()).code,
            "operation_failed"
        );
        assert_eq!(
            String::from(CommandError::from("plain failure")),
            "plain failure"
        );
    }

    #[tokio::test]
    async fn read_only_commands_project_the_runtime() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let snapshot = super::runtime_snapshot(state.clone()).expect("snapshot");
        assert!(snapshot.schema_version >= 1);
        assert!(snapshot.generated_at_unix_ms > 0);
        let owner = super::owner_snapshot(state.clone()).expect("owner snapshot");
        assert_eq!(owner.runtime.schema_version, snapshot.schema_version);
        assert!(owner.clients.is_empty());
        let error = super::owner_agent_incarnation(state.clone(), "missing".to_string())
            .expect_err("unknown incarnation");
        assert_eq!(error.code, "not_found");
        let hub = synthetic_hub(state.inner());
        let source = hub.discover().await.unwrap().remove(0);
        let registered = hub.attach(&source).await.unwrap();
        let incarnation =
            super::owner_agent_incarnation(state.clone(), registered.public_id.clone())
                .expect("incarnation lookup")
                .expect("attached incarnation");
        assert!(!incarnation.current_instance_id.is_empty());
        let endpoint = super::diagnostics_endpoint(state.clone()).expect("endpoint");
        if let Some(endpoint) = endpoint.endpoint {
            let address: std::net::SocketAddr = endpoint.parse().expect("address");
            assert!(address.ip().is_loopback());
        }
        assert_eq!(super::service_settings(state.clone()).mode, "standalone");
        assert_eq!(
            super::sign_in_status(state.clone()).state,
            crate::auth::SignInState::Idle
        );
        let _ = super::cancel_cloud_sign_in(app.handle(), state.clone());
        let rows = super::list_sources(state.clone()).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].product, "synthetic");
        assert_eq!(rows[0].status, "off");
        assert_eq!(
            super::open_logs_folder(state.clone()).unwrap_err().message,
            "The Hub logs folder is unavailable."
        );
        std::fs::create_dir_all(app.state_dir().join("logs")).unwrap();
        // The folder exists; opening it is delegated to the OS and not asserted.
        assert!(super::open_external_url("not a url".to_string()).is_err());
    }

    #[tokio::test]
    async fn source_listing_and_toggling_use_real_discovery_and_attachment() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let hub = synthetic_hub(state.inner());
        let rows = super::list_sources(state.clone()).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "synthetic-registration");
        assert_eq!(rows[0].product, "synthetic");
        assert_eq!(rows[0].status, "unsupported");
        assert_eq!(
            rows[0].detail.as_deref(),
            Some("This agent type is not supported yet.")
        );
        assert!(!hub
            .owner_catalog()
            .unwrap()
            .iter()
            .any(|instance| instance.checked));

        let enabled = super::set_source_remote_enabled(
            app.handle(),
            state.clone(),
            "synthetic-registration".to_string(),
            true,
        )
        .await
        .expect("enable");
        assert_eq!(enabled.len(), 1);
        let registered = hub.owner_catalog().unwrap();
        assert_eq!(registered.len(), 1);
        assert_eq!(enabled[0].id, registered[0].public_id);
        assert_eq!(
            enabled[0].agent_id.as_deref(),
            Some(registered[0].public_id.as_str())
        );
        assert!(hub
            .owner_catalog()
            .unwrap()
            .iter()
            .any(|instance| instance.checked));

        let disabled = super::set_source_remote_enabled(
            app.handle(),
            state.clone(),
            "synthetic-registration".to_string(),
            false,
        )
        .await
        .expect("disable");
        assert_eq!(disabled.len(), 1);
        assert!(!hub
            .owner_catalog()
            .unwrap()
            .iter()
            .any(|instance| instance.checked));

        // An unknown id cannot be enabled, but disabling it is idempotent.
        let error = super::set_source_remote_enabled(
            app.handle(),
            state.clone(),
            "missing".to_string(),
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.message,
            "This agent is not available. Refresh and try again."
        );
        super::set_source_remote_enabled(app.handle(), state.clone(), "missing".to_string(), false)
            .await
            .unwrap();
    }

    async fn access_server(
        status: &'static str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::AsyncWriteExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            crate::test_support::http::read_http_request(&mut stream)
                .await
                .expect("complete request");
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        (format!("http://{address}"), task)
    }

    #[tokio::test]
    async fn access_pairing_uses_the_configured_access_service() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        state
            .runtime()
            .unwrap()
            .reconfigure(crate::test_support::INSTALLATION, None, Some("127.0.0.1:1"))
            .await
            .unwrap();
        let (origin, server) = access_server(
            "200 OK",
            r#"{"token":"t","hostId":"access-host","pairingUri":"whalerein://pair?invitation=abc","expiresAtUnixMs":9999999999999}"#,
        )
        .await;
        let view = super::begin_pairing(
            app.handle(),
            state.clone(),
            Some((origin, Some("access-host".into()))),
        )
        .await
        .expect("access invitation");
        assert_eq!(view.invitation, "whalerein://pair?invitation=abc");
        assert_eq!(view.expires_at_unix_ms, Some(9999999999999));
        assert_eq!(
            Some(view.fingerprint),
            state.identity().map(|identity| identity.fingerprint())
        );
        assert_eq!(super::pairing_status(state.clone()).state, "waiting");
        server.await.unwrap();
        super::cancel_standalone_pairing(app.handle(), state).unwrap();
    }

    #[tokio::test]
    async fn access_pairing_falls_back_to_installation_id_and_reports_rejection() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        state
            .runtime()
            .unwrap()
            .reconfigure(crate::test_support::INSTALLATION, None, Some("127.0.0.1:1"))
            .await
            .unwrap();
        // When WHALEREIN_HUB_HOST_ID is absent or whitespace-only, Access
        // pairing falls back to the runtime installation id (matching WebSocket
        // transport host-id resolution) instead of failing with a missing-id
        // error.
        let (origin, server) = access_server(
            "200 OK",
            r#"{"token":"fallback","hostId":"test-installation","pairingUri":"whalerein://pair?v=1&access=http%3A%2F%2F127.0.0.1&token=fallback","expiresAtUnixMs":4102444800000}"#,
        )
        .await;
        let view = super::begin_pairing(
            app.handle(),
            state.clone(),
            Some((origin, Some("   ".into()))),
        )
        .await
        .expect("fallback to installation id");
        assert!(view.invitation.contains("token=fallback"));
        server.await.unwrap();

        let (origin, server) = access_server("500 Internal Server Error", "{}").await;
        let error = super::begin_pairing(
            app.handle(),
            state,
            Some((origin, Some("  access-host  ".into()))),
        )
        .await
        .map(|_| ())
        .expect_err("access rejected");
        assert_eq!(error.code, "unavailable");
        assert_eq!(
            error.message,
            "Access could not create the pairing invitation."
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn standalone_pairing_shows_the_host_identity_fingerprint() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let expected = state.identity().expect("identity").fingerprint();
        let view = super::begin_pairing(app.handle(), state.clone(), None)
            .await
            .expect("pairing invitation");
        assert_eq!(
            view.fingerprint.to_ascii_lowercase(),
            expected.to_ascii_lowercase()
        );
        assert_eq!(view.fingerprint.len(), 64);
        assert!(view
            .fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit()));
    }

    #[tokio::test]
    async fn pairing_lifecycle_moves_from_idle_to_waiting_and_cancelled() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        assert_eq!(super::pairing_status(state.clone()).state, "idle");

        let view = super::begin_pairing(app.handle(), state.clone(), None)
            .await
            .expect("pairing invitation");
        assert!(view.invitation.starts_with("whalerein://pair?invitation="));
        assert_eq!(
            view.fingerprint,
            state.identity().expect("identity").fingerprint()
        );
        assert!(view.expires_at_unix_ms.unwrap() > whalerein_hub::util::now_unix_ms());
        assert_eq!(super::pairing_status(state.clone()).state, "waiting");

        let query = view
            .invitation
            .strip_prefix("whalerein://pair?")
            .expect("pair query");
        let (inv_part, secret_part) = query.split_once("&secret=").expect("secret param");
        let invitation_id = inv_part
            .strip_prefix("invitation=")
            .expect("invitation param");

        super::cancel_standalone_pairing(app.handle(), state.clone()).unwrap();
        assert_eq!(super::pairing_status(state.clone()).state, "idle");

        // Cancelling Standalone pairing must revoke the issued local
        // invitation so it can no longer be redeemed.
        let hub = state.hub().unwrap();
        let redeemed = hub.redeem_pairing_invitation(
            invitation_id,
            secret_part,
            &whalerein_hub::DeviceId::parse("phone-1").unwrap(),
            whalerein_hub::PublicKeyRef::from_public_key(b"pk-1"),
        );
        assert!(
            matches!(redeemed, Err(whalerein_hub::HubError::InvitationInvalid)),
            "expected cancelled invitation to be rejected, got {redeemed:?}"
        );

        *state
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(crate::state::PendingPairing {
                expires_at_unix_ms: 1,
                local_invitation_id: None,
            });
        let expired = super::pairing_status(state.clone());
        assert_eq!(expired.state, "expired");
        assert_eq!(
            expired.detail.as_deref(),
            Some("The invitation expired; create a new one.")
        );
    }

    #[tokio::test]
    async fn window_commands_open_and_close_real_mock_windows() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        super::open_pairing_window(app.handle()).unwrap();
        assert!(app.handle().get_webview_window("pairing").is_some());
        super::open_advanced_window(app.handle()).unwrap();
        assert!(app.handle().get_webview_window("advanced").is_some());
        super::close_window(app.handle(), "pairing".to_string()).unwrap();
        super::close_window(app.handle(), "missing".to_string()).unwrap();
    }

    #[tokio::test]
    async fn codex_commands_explain_missing_profiles() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let error = super::connect_codex(state.clone(), "missing".to_string())
            .await
            .map(|_| ())
            .expect_err("missing Codex profile");
        assert_eq!(
            error.message,
            "This Codex profile is no longer available. Refresh agents and try again."
        );
        let error = super::restart_codex_client(
            state.clone(),
            "missing".to_string(),
            crate::codex_setup::Client::Cli,
        )
        .await
        .unwrap_err();
        assert_eq!(error.message, "This Codex profile is no longer available.");
    }

    #[tokio::test]
    async fn dsh_setup_reports_unavailable_profiles() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let error = super::apply_dsh_app_server(state.clone(), "missing".to_string())
            .await
            .map(|_| ())
            .expect_err("DSH adapter unavailable");
        assert_eq!(error.message, "The DSH App Server is unavailable.");

        let bundle = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let adapter = Arc::new(
            whalerein_hub_dsh::DshAdapter::new(
                whalerein_hub_dsh::DshConfig::new(bundle.path()).with_dsh_home(home.path()),
            )
            .unwrap(),
        );
        state.products().set_dsh(Some(adapter));
        let error = super::apply_dsh_app_server(state.clone(), "missing".to_string())
            .await
            .map(|_| ())
            .expect_err("DSH profile unavailable");
        assert_eq!(error.message, "This DSH profile is no longer available.");
    }

    #[tokio::test]
    async fn device_commands_fail_cleanly_without_a_relay_and_run_with_one() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        // No relay means no router, so owner device commands are unavailable.
        for error in [
            super::disconnect_device(app.handle(), state.clone(), "device".to_string())
                .unwrap_err()
                .message,
            super::revoke_device(app.handle(), state.clone(), "device".to_string())
                .unwrap_err()
                .message,
            super::decide_pairing(app.handle(), state.clone(), "claim".to_string(), true)
                .unwrap_err()
                .message,
        ] {
            assert_eq!(error, "The Host relay is unavailable.");
        }

        state
            .runtime()
            .unwrap()
            .reconfigure(crate::test_support::INSTALLATION, None, Some("127.0.0.1:1"))
            .await
            .unwrap();
        super::disconnect_device(app.handle(), state.clone(), "device".to_string())
            .expect("disconnect unknown device");
        super::revoke_device(app.handle(), state.clone(), "device".to_string())
            .expect("revoking an unknown device is idempotent");
        let decided = super::decide_pairing(app.handle(), state.clone(), "claim".to_string(), true);
        assert!(decided.is_err());
        let owner = super::owner_snapshot(state.clone()).unwrap();
        assert!(owner.clients.is_empty());
    }

    #[test]
    fn build_views_marks_unstable_identity_conflicts_and_read_only_rows() {
        let mut unstable = discovered("dsh", "DSH · web · :3080", InstallState::Installed, true);
        unstable.candidate.agent_key.clear();
        let rows = build_views(&[unstable], &[], |_| None);
        assert_eq!(rows[0].status, "identityUnstable");
        assert!(!rows[0].can_toggle);
        assert_eq!(
            rows[0].detail.as_deref(),
            Some("Open the Agent with a durable profile before enabling remote control.")
        );

        // Codex does not require live discovery, so a conflict on a connected
        // registration is surfaced verbatim.
        let label = "Codex · shared";
        let mut catalog = catalog_instance("public-codex", "codex", label, true, true);
        catalog.conflict = true;
        let rows = build_views(&[], &[catalog], |_| None);
        assert!(rows[0].conflict);
        assert_eq!(rows[0].status, "ready");

        // A shared opt-in Codex profile is read-only; when it is down the tray
        // explains how to connect it instead of offering a dead switch.
        let mut shared = discovered("codex", label, InstallState::Installed, false);
        shared.candidate.store = whalerein_hub::StoreKind::Shared {
            store_id: "store".to_string(),
            opt_in: true,
        };
        let offline = catalog_instance("public-codex", "codex", label, false, false);
        let rows = build_views(&[shared.clone()], &[offline], |_| {
            Some("public-codex".into())
        });
        assert_eq!(rows.len(), 1);
        assert!(rows[0].read_only);
        assert_eq!(rows[0].status, "notRunning");
        assert_eq!(
            rows[0].detail.as_deref(),
            Some("Select Connect Codex to set up a shared App Server.")
        );
    }

    #[tokio::test]
    async fn configuration_commands_round_trip_through_the_service_state() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        assert_eq!(super::service_settings(state.clone()).mode, "standalone");
        let relay = super::set_standalone_relay(
            app.handle(),
            state.clone(),
            "relay.example:1883".to_string(),
        )
        .await
        .unwrap();
        assert_eq!(
            relay.standalone_relay.as_deref(),
            Some("relay.example:1883")
        );
        let cloud = super::switch_service_mode(
            app.handle(),
            state.clone(),
            "cloud".to_string(),
            "production".to_string(),
        )
        .await
        .unwrap();
        assert_eq!(cloud.mode, "cloud");
        assert_eq!(super::service_settings(state.clone()).mode, "cloud");

        // A waiting attempt is not restarted and can be cancelled.
        state.set_sign_in_view(
            crate::auth::SignInView::new(crate::auth::SignInState::Waiting),
            5,
        );
        let waiting = super::begin_cloud_sign_in(app.handle(), state.clone())
            .await
            .unwrap();
        assert_eq!(waiting.state, crate::auth::SignInState::Waiting);
        let idle = super::cancel_cloud_sign_in(app.handle(), state.clone());
        assert_eq!(idle.state, crate::auth::SignInState::Idle);

        // A signed-out account makes retry and sign-out purely local.
        super::retry_cloud(app.handle(), state.clone())
            .await
            .unwrap();
        super::sign_out_cloud(app.handle(), state.clone())
            .await
            .unwrap();
        assert_eq!(
            super::sign_in_status(state.clone()).state,
            crate::auth::SignInState::Idle
        );
    }

    /// Discovery and attachment fixture for product-specific command branches.
    struct FixtureAdapter {
        product: &'static str,
        live: bool,
        locator: Option<std::path::PathBuf>,
        descriptor: String,
        store: whalerein_hub::StoreKind,
        install: InstallState,
        attachable: bool,
    }

    struct FixtureConnection {
        identity: whalerein_hub::InstanceIdentity,
        capabilities: whalerein_hub::CapabilitySet,
    }

    #[async_trait::async_trait]
    impl whalerein_hub::AgentConnection for FixtureConnection {
        fn identity(&self) -> &whalerein_hub::InstanceIdentity {
            &self.identity
        }

        fn capabilities(&self) -> &whalerein_hub::CapabilitySet {
            &self.capabilities
        }

        async fn list_sessions(
            &self,
            _cursor: Option<String>,
        ) -> Result<whalerein_hub::SessionPage, whalerein_hub::AdapterError> {
            Err(whalerein_hub::AdapterError::Internal(
                "fixture has no session inventory".to_string(),
            ))
        }

        async fn read_history(
            &self,
            _session: &whalerein_hub::NativeSessionId,
            _cursor: Option<whalerein_hub::HistoryCursor>,
            _limit: usize,
        ) -> Result<whalerein_hub::HistoryPage, whalerein_hub::AdapterError> {
            Err(whalerein_hub::AdapterError::Internal(
                "fixture has no history".to_string(),
            ))
        }

        async fn read_state(
            &self,
            _session: &whalerein_hub::NativeSessionId,
        ) -> Result<whalerein_hub::RuntimeState, whalerein_hub::AdapterError> {
            Err(whalerein_hub::AdapterError::Internal(
                "fixture has no runtime state".to_string(),
            ))
        }

        async fn watch(
            &self,
            _session: &whalerein_hub::NativeSessionId,
            _interests: whalerein_hub::Interests,
        ) -> Result<whalerein_hub::WatchStream, whalerein_hub::AdapterError> {
            Err(whalerein_hub::AdapterError::Unsupported)
        }

        async fn execute(
            &self,
            _command: whalerein_hub::NativeCommand,
        ) -> Result<whalerein_hub::ExecutionOutcome, whalerein_hub::AdapterError> {
            Err(whalerein_hub::AdapterError::Unsupported)
        }
    }

    #[async_trait::async_trait]
    impl whalerein_hub::AgentAdapter for FixtureAdapter {
        fn product_key(&self) -> &'static str {
            self.product
        }

        async fn discover(
            &self,
        ) -> Result<Vec<whalerein_hub::AgentCandidate>, whalerein_hub::AdapterError> {
            Ok(vec![whalerein_hub::AgentCandidate {
                product: self.product.to_string(),
                agent_key: format!("{}-agent", self.product),
                profile: "web".to_string(),
                locator: self
                    .locator
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                display_hint: self.product.to_string(),
                instance_id: None,
                registration_key: format!("{}-registration", self.product),
                label: format!("{} · web", self.product),
                endpoint: whalerein_hub::EndpointRef {
                    fingerprint: format!("{}-fingerprint", self.product),
                    descriptor: self.descriptor.clone(),
                },
                store: self.store.clone(),
                install: self.install.clone(),
                live: self.live,
            }])
        }

        async fn attach(
            &self,
            candidate: &whalerein_hub::AgentCandidate,
        ) -> Result<whalerein_hub::AttachedInstance, whalerein_hub::AdapterError> {
            if !self.attachable {
                return Err(whalerein_hub::AdapterError::AttachmentRejected(
                    "fixture is discovery-only".to_string(),
                ));
            }
            let capabilities = whalerein_hub::CapabilitySet::default();
            let identity = whalerein_hub::InstanceIdentity {
                product_key: candidate.product.clone(),
                registration: candidate.registration_key.clone(),
                incarnation: "fixture-incarnation".to_string(),
                label: candidate.label.clone(),
                store: candidate.store.clone(),
            };
            Ok(whalerein_hub::AttachedInstance {
                identity: identity.clone(),
                capabilities: capabilities.clone(),
                features: whalerein_hub::SourceFeatures::default(),
                connection: Arc::new(FixtureConnection {
                    identity,
                    capabilities,
                }),
            })
        }
    }

    fn register_fixture(
        state: &AppState,
        product: &'static str,
        live: bool,
        locator: Option<std::path::PathBuf>,
        descriptor: &str,
    ) {
        register_install_fixture(
            state,
            product,
            live,
            locator,
            descriptor,
            InstallState::Installed,
            false,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn register_install_fixture(
        state: &AppState,
        product: &'static str,
        live: bool,
        locator: Option<std::path::PathBuf>,
        descriptor: &str,
        install: InstallState,
        attachable: bool,
    ) {
        state
            .hub()
            .unwrap()
            .register_adapter(Arc::new(FixtureAdapter {
                product,
                live,
                locator,
                descriptor: descriptor.to_string(),
                store: whalerein_hub::StoreKind::Shared {
                    store_id: "store".to_string(),
                    opt_in: true,
                },
                install,
                attachable,
            }))
            .unwrap();
    }

    #[tokio::test]
    async fn connect_codex_builds_instructions_for_a_dormant_profile() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let profile = tempfile::tempdir().unwrap();
        register_fixture(
            state.inner(),
            "codex",
            false,
            Some(profile.path().to_path_buf()),
            "unix:/tmp/custom-codex.sock",
        );
        let view = super::connect_codex(state.clone(), "codex-registration".to_string())
            .await
            .expect("setup instructions");
        let super::CodexConnectionView::Setup { instructions } = view else {
            panic!("a dormant profile returns setup instructions");
        };
        assert!(!instructions.automatic);
        assert!(instructions
            .server_command
            .as_deref()
            .unwrap_or_default()
            .contains("unix:///tmp/custom-codex.sock"));
        assert!(instructions.cli_command.contains("--remote"));

        // The restart command rejects a custom socket before launching anything.
        assert!(super::restart_codex_client(
            state.clone(),
            "codex-registration".to_string(),
            crate::codex_setup::Client::Cli,
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn connect_codex_explains_missing_profile_paths() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        register_fixture(state.inner(), "codex", false, None, "unix:/tmp/codex.sock");
        let error = super::connect_codex(state.clone(), "codex-registration".to_string())
            .await
            .map(|_| ())
            .expect_err("profile without a locator");
        assert_eq!(error.message, "The Codex profile is unavailable.");

        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let profile = tempfile::tempdir().unwrap();
        register_fixture(
            state.inner(),
            "codex",
            false,
            Some(profile.path().to_path_buf()),
            "tcp:127.0.0.1:9999",
        );
        let error = super::connect_codex(state.clone(), "codex-registration".to_string())
            .await
            .map(|_| ())
            .expect_err("profile without a socket");
        assert_eq!(
            error.message,
            "Hub needs a local App Server socket to connect Codex."
        );
    }

    #[tokio::test]
    async fn dsh_setup_runs_against_the_discovered_profile() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let bundle = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        state.products().set_dsh(Some(Arc::new(
            whalerein_hub_dsh::DshAdapter::new(
                whalerein_hub_dsh::DshConfig::new(bundle.path()).with_dsh_home(home.path()),
            )
            .unwrap(),
        )));
        register_fixture(state.inner(), "dsh", false, None, "dsh:endpoint");
        let error = super::apply_dsh_app_server(state.clone(), "dsh-profile:dsh-agent".to_string())
            .await
            .map(|_| ())
            .expect_err("profile without a locator");
        assert_eq!(error.message, "The DSH profile is unavailable.");
    }

    #[test]
    fn quit_and_sign_out_dialog_decisions_are_pure() {
        assert!(quit_confirmation(0).is_none());
        let (title, message) = quit_confirmation(1).expect("one device");
        assert_eq!(title, "Quit WhaleRein Hub?");
        assert!(message.ends_with("1 connected device will be disconnected."));
        let (_, message) = quit_confirmation(3).expect("three devices");
        assert!(message.ends_with("3 connected devices will be disconnected."));

        assert!(sign_out_notice(true).is_none());
        let (message, title) = sign_out_notice(false).expect("remote warning");
        assert_eq!(title, "Cloud Host status");
        assert!(message.contains("could not confirm"));
    }

    #[test]
    fn diagnostics_documents_round_trip_and_failures_are_safe() {
        let app = MockApp::new();
        let state = app.state();
        let error = diagnostics_document(&state).expect_err("no runtime yet");
        assert_eq!(error.code, "operation_failed");

        let dir = tempfile::tempdir().unwrap();
        let error = save_diagnostics(dir.path(), b"{}").expect_err("directory target");
        assert_eq!(error.message, "Could not save Hub diagnostics.");
    }

    #[tokio::test]
    async fn diagnostics_documents_serialize_the_runtime_snapshot() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let bytes = diagnostics_document(&state).expect("diagnostics bytes");
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let schema = value["schemaVersion"]
            .as_u64()
            .or_else(|| value["schema_version"].as_u64())
            .expect("schema version");
        assert!(schema >= 1);
        assert!(value["cloud"]["state"].is_string());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("diagnostics.json");
        save_diagnostics(&path, &bytes).expect("saved");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[tokio::test]
    async fn logs_directory_requires_an_existing_folder() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let error = logs_directory(&state).expect_err("missing logs folder");
        assert_eq!(error.message, "The Hub logs folder is unavailable.");
        let logs = app.state_dir().join("host").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        assert_eq!(logs_directory(&state).unwrap(), logs);
    }

    #[tokio::test]
    async fn quit_with_no_devices_runs_the_bounded_shutdown_then_exits() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&exited);
        super::quit_hub_with(app.handle(), state.clone(), move |_| {
            flag.store(true, std::sync::atomic::Ordering::Release);
        })
        .await
        .expect("quit");
        assert!(exited.load(std::sync::atomic::Ordering::Acquire));
        assert!(state.runtime().is_err());
    }

    #[tokio::test]
    async fn connecting_a_live_codex_profile_attaches_and_shares_it() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        register_install_fixture(
            state.inner(),
            "codex",
            true,
            None,
            "unix:/tmp/codex.sock",
            InstallState::Installed,
            true,
        );
        let view = super::connect_codex(state.clone(), "codex-registration".to_string())
            .await
            .expect("connected view");
        let super::CodexConnectionView::Connected { sources } = view else {
            panic!("a live profile connects instead of showing setup");
        };
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].product, "codex");
        assert!(sources[0].read_only);
        assert!(sources[0].remote_enabled);
        assert!(state
            .hub()
            .unwrap()
            .owner_catalog()
            .unwrap()
            .iter()
            .any(|instance| instance.checked));
    }

    #[tokio::test]
    async fn enabling_a_live_dsh_profile_attaches_it_after_setup() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        register_install_fixture(
            state.inner(),
            "dsh",
            true,
            None,
            "dsh:endpoint",
            InstallState::Installed,
            true,
        );
        super::list_sources(state.clone())
            .await
            .expect("cached discovery");
        let rows = super::set_source_remote_enabled(
            app.handle(),
            state.clone(),
            "dsh-profile:dsh-agent".to_string(),
            true,
        )
        .await
        .expect("dsh enabled");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].product, "dsh");
        assert!(rows[0].remote_enabled);
    }

    #[tokio::test]
    async fn enabling_a_dsh_profile_without_its_plugin_reports_setup_failure() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        register_install_fixture(
            state.inner(),
            "dsh",
            false,
            None,
            "dsh:endpoint",
            InstallState::InstalledWithoutPlugin,
            true,
        );
        super::list_sources(state.clone())
            .await
            .expect("cached discovery");
        let error = super::set_source_remote_enabled(
            app.handle(),
            state,
            "dsh-profile:dsh-agent".to_string(),
            true,
        )
        .await
        .expect_err("setup failure");
        assert_eq!(
            error.message,
            "the DSH adapter is not available in this build"
        );
    }

    #[tokio::test]
    async fn enabling_requires_a_live_source_and_a_durable_profile() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        register_install_fixture(
            state.inner(),
            "codex",
            false,
            None,
            "unix:/tmp/codex.sock",
            InstallState::Installed,
            true,
        );
        super::list_sources(state.clone())
            .await
            .expect("cached discovery");
        let error = super::set_source_remote_enabled(
            app.handle(),
            state.clone(),
            "codex-registration".to_string(),
            true,
        )
        .await
        .expect_err("dormant source");
        assert_eq!(error.message, "Connect this agent before enabling sharing.");

        // A cached candidate without a durable agent key cannot be enabled.
        let mut unstable = discovered("dsh", "DSH · unstable", InstallState::Installed, true);
        unstable.candidate.agent_key.clear();
        super::cache_sources(state.inner(), std::slice::from_ref(&unstable));
        let id = super::source_owner_id(&unstable);
        let error = super::enable_source(state.inner(), &id)
            .await
            .expect_err("unstable identity");
        assert_eq!(
            error.message,
            "Open the Agent with a durable profile before enabling remote control."
        );
    }

    #[tokio::test]
    async fn discovered_source_finders_match_ids_and_read_only_profiles() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let hub = state.hub().unwrap();
        register_fixture(state.inner(), "codex", false, None, "unix:/tmp/codex.sock");
        register_fixture(state.inner(), "dsh", false, None, "dsh:endpoint");
        let discovered = hub.discover().await.unwrap();

        let codex = codex_source(state.products(), &hub, &discovered, "codex-registration")
            .expect("codex source");
        assert_eq!(codex.product_key, "codex");
        assert!(codex_source(state.products(), &hub, &discovered, "missing").is_none());
        assert!(codex_source(state.products(), &hub, &discovered, "dsh-registration").is_none());

        let dsh =
            dsh_source(&hub, discovered.clone(), "dsh-profile:dsh-agent").expect("dsh source");
        assert_eq!(dsh.product_key, "dsh");
        assert!(dsh_source(&hub, discovered, "missing").is_none());
    }

    #[test]
    fn external_opener_only_reports_spawn_failures() {
        let _guard = crate::test_support::env_lock();
        // The OS opener is spawned with one argument; a missing target is the
        // opener's error, not a spawn failure here.
        assert!(
            super::open_with_system(std::ffi::OsStr::new("/definitely/not/a/whalerein-path"))
                .is_ok()
        );
    }

    #[tokio::test]
    async fn commands_report_an_uninitialized_service_selection() {
        let app = MockApp::new();
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        assert_eq!(
            super::switch_service_mode(
                app.handle(),
                state.clone(),
                "cloud".to_string(),
                "production".to_string(),
            )
            .await
            .unwrap_err()
            .message,
            "The Hub service is not initialized."
        );
        assert_eq!(
            super::set_standalone_relay(
                app.handle(),
                state.clone(),
                "relay.example:1883".to_string(),
            )
            .await
            .unwrap_err()
            .message,
            "The Hub service is not initialized."
        );
        assert_eq!(
            super::retry_cloud(app.handle(), state.clone())
                .await
                .unwrap_err()
                .message,
            "The Hub service is not initialized."
        );
        assert_eq!(
            super::sign_out_cloud(app.handle(), state.clone())
                .await
                .unwrap_err()
                .message,
            "The Hub service is not initialized."
        );
    }

    #[tokio::test]
    async fn enabling_an_already_registered_source_skips_attachment() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let hub = synthetic_hub(state.inner());
        let source = hub.discover().await.unwrap().remove(0);
        let registered = hub.attach(&source).await.unwrap();
        let rows = super::set_source_remote_enabled(
            app.handle(),
            state.clone(),
            registered.public_id.clone(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, registered.public_id);
        assert!(rows[0].remote_enabled);
    }

    #[tokio::test]
    async fn standalone_pairing_requires_a_bound_standalone_authority() {
        // A Hub without a bound authority cannot issue local invitations.
        let app = MockApp::new();
        app.configure(Mode::Cloud, None);
        let _runtime = start_runtime_without_authority(&app).await;
        let state = app.state();
        let error = super::begin_standalone_pairing(app.handle(), state)
            .await
            .map(|_| ())
            .expect_err("no standalone authority");
        assert_eq!(error.message, "Standalone pairing requires Standalone mode");
    }

    #[tokio::test]
    async fn signed_out_cloud_hub_with_local_standalone_authority_rejects_standalone_pairing() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        app.configure(Mode::Cloud, None);
        let state = app.state();
        let error = super::begin_standalone_pairing(app.handle(), state)
            .await
            .map(|_| ())
            .expect_err("signed-out Cloud Hub must not issue Standalone pairing invitations");
        assert_eq!(error.message, "Standalone pairing requires Standalone mode");
    }

    #[tokio::test]
    async fn enable_source_finds_unregistered_candidate_with_cold_discovery_cache() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let hub = synthetic_hub(state.inner());
        let source = hub.discover().await.unwrap().remove(0);
        let owner_id = super::source_owner_id(&source);
        // Discovery cache in state is intentionally cold (list_sources was not called).
        let rows = super::enable_source(state.inner(), &owner_id)
            .await
            .expect("enable_source must discover unregistered candidate by source_owner_id");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].remote_enabled);
    }
}
