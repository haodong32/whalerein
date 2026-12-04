//! Product-specific tray presentation and setup extensions.
//!
//! `host/hub` stays completely product-agnostic. Any product-specific status
//! mapping, row enrichment, pre-enable health gating, or installation hook
//! needed by the tray UI lives behind [`ProductExtension`] here, keeping
//! `commands.rs` free of per-product branches when new Agent products are added.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use whalerein_hub::{DiscoveredSource, InstallState, StoreKind};

use crate::commands::{SourceState, SourceStatus, SourceView};

pub(crate) enum SetupPreparation {
    /// No extra setup needed; proceed directly to attach/enable.
    Ready,
    /// Setup succeeded (or is pending restart), so the UI should show `needsRestart`.
    NeedsRestart,
    /// Setup succeeded without requiring a restart; rediscover before attaching.
    Rediscover,
    /// Setup failed with a user-facing message.
    Failed(String),
}

fn off_state() -> SourceState {
    SourceState {
        status: SourceStatus::Off,
        remote_enabled: false,
        can_toggle: true,
        detail: None,
    }
}

fn not_running_state() -> SourceState {
    SourceState {
        status: SourceStatus::NotRunning,
        remote_enabled: false,
        can_toggle: false,
        detail: Some("Start this agent first."),
    }
}

fn unsupported_state(detail: &'static str) -> SourceState {
    SourceState {
        status: SourceStatus::Unsupported,
        remote_enabled: false,
        can_toggle: false,
        detail: Some(detail),
    }
}

#[async_trait]
pub(crate) trait ProductExtension: Send + Sync {
    fn product_key(&self) -> &'static str;

    fn setup_menu(&self) -> (&'static str, &'static str) {
        ("share", "Install plugin…")
    }

    fn candidate_state(&self, install: &InstallState, live: bool) -> SourceState;

    fn owner_row_id(&self, source: &DiscoveredSource) -> String {
        source.candidate.registration_key.clone()
    }

    fn is_read_only(&self, _source: &DiscoveredSource) -> bool {
        false
    }

    fn detail_override(&self, _state: &SourceState, _source: &DiscoveredSource) -> Option<String> {
        None
    }

    fn restart_detail(&self) -> &'static str {
        "Quit and reopen this agent to finish setup. Restarting WhaleRein Hub is not enough."
    }

    fn requires_live_discovery(&self) -> bool {
        false
    }

    async fn enrich_rows(&self, _rows: &mut [(&DiscoveredSource, &mut SourceView)]) {}

    async fn check_ready_to_enable(&self, _source: &DiscoveredSource) -> Result<(), String> {
        Ok(())
    }

    async fn prepare_for_enable(&self, _source: &DiscoveredSource) -> SetupPreparation {
        SetupPreparation::Ready
    }
}

struct DshProduct {
    adapter: RwLock<Option<Arc<whalerein_hub_dsh::DshAdapter>>>,
}

impl DshProduct {
    fn new(adapter: Option<Arc<whalerein_hub_dsh::DshAdapter>>) -> Self {
        Self {
            adapter: RwLock::new(adapter),
        }
    }

    fn set_adapter(&self, adapter: Option<Arc<whalerein_hub_dsh::DshAdapter>>) {
        *self
            .adapter
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = adapter;
    }

    fn adapter(&self) -> Option<Arc<whalerein_hub_dsh::DshAdapter>> {
        self.adapter
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

#[async_trait]
impl ProductExtension for DshProduct {
    fn product_key(&self) -> &'static str {
        "dsh"
    }

    fn candidate_state(&self, install: &InstallState, live: bool) -> SourceState {
        match install {
            InstallState::Installed if live => off_state(),
            InstallState::Installed => SourceState {
                status: SourceStatus::NeedsRestart,
                remote_enabled: false,
                can_toggle: false,
                detail: Some(self.restart_detail()),
            },
            // Profiles available to the plugin manager can be set up before
            // a process has exposed an App Server endpoint.
            InstallState::InstalledWithoutPlugin => SourceState {
                status: SourceStatus::NeedsSetup,
                remote_enabled: false,
                can_toggle: true,
                detail: Some("Set up @whalerein/dsh-app-server for this profile."),
            },
            InstallState::Unsupported => {
                unsupported_state("This DSH installation is not supported.")
            }
            InstallState::NotInstalled => unsupported_state("DSH is not installed on this device."),
        }
    }

    fn owner_row_id(&self, source: &DiscoveredSource) -> String {
        if !source.candidate.agent_key.is_empty() {
            format!("dsh-profile:{}", source.candidate.agent_key)
        } else {
            source.candidate.registration_key.clone()
        }
    }

    fn restart_detail(&self) -> &'static str {
        "Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough."
    }

    fn requires_live_discovery(&self) -> bool {
        true
    }

    async fn enrich_rows(&self, rows: &mut [(&DiscoveredSource, &mut SourceView)]) {
        let Some(dsh) = self.adapter() else {
            return;
        };
        let candidates: Vec<_> = rows.iter().map(|(source, _)| &source.candidate).collect();
        let Some(health) = dsh.app_server_healths(&candidates).await else {
            return;
        };
        for ((_, row), health) in rows.iter_mut().zip(health) {
            row.app_server = health;
            if let Some(app_server) = &row.app_server {
                row.can_toggle = row.remote_enabled
                    || app_server.state == whalerein_hub_dsh::AppServerState::Ready;
            }
        }
    }

    async fn check_ready_to_enable(&self, source: &DiscoveredSource) -> Result<(), String> {
        let Some(dsh) = self.adapter() else {
            return Ok(());
        };
        if dsh
            .app_server_health(&source.candidate)
            .await
            .is_some_and(|app_server| app_server.state != whalerein_hub_dsh::AppServerState::Ready)
        {
            return Err("Get the DSH App Server ready before turning on remote control.".into());
        }
        Ok(())
    }

    async fn prepare_for_enable(&self, source: &DiscoveredSource) -> SetupPreparation {
        if source.candidate.install == InstallState::Installed {
            return SetupPreparation::Ready;
        }
        let Some(dsh) = self.adapter() else {
            return SetupPreparation::Failed(
                "the DSH adapter is not available in this build".to_string(),
            );
        };
        let restart_required = match dsh.install_candidate_plugin(&source.candidate).await {
            whalerein_hub_dsh::InstallOutcome::Installed { restart_required } => restart_required,
            whalerein_hub_dsh::InstallOutcome::AlreadyInstalled => false,
            whalerein_hub_dsh::InstallOutcome::Unsupported { detail }
            | whalerein_hub_dsh::InstallOutcome::Failed { detail } => {
                return SetupPreparation::Failed(detail);
            }
        };
        if restart_required || !source.candidate.live {
            SetupPreparation::NeedsRestart
        } else {
            SetupPreparation::Rediscover
        }
    }
}

struct CodexProduct;

#[async_trait]
impl ProductExtension for CodexProduct {
    fn product_key(&self) -> &'static str {
        "codex"
    }

    fn setup_menu(&self) -> (&'static str, &'static str) {
        ("connect", "Connect…")
    }

    fn candidate_state(&self, install: &InstallState, live: bool) -> SourceState {
        match install {
            InstallState::Installed if live => off_state(),
            InstallState::Installed => not_running_state(),
            InstallState::NotInstalled | InstallState::Unsupported => SourceState {
                status: SourceStatus::NeedsSetup,
                remote_enabled: false,
                can_toggle: false,
                detail: Some("Install a compatible Codex App Server to set up this agent."),
            },
            _ => unsupported_state("This Codex installation is not supported."),
        }
    }

    fn is_read_only(&self, source: &DiscoveredSource) -> bool {
        matches!(
            source.candidate.store,
            StoreKind::Shared { opt_in: true, .. }
        )
    }

    fn detail_override(&self, state: &SourceState, source: &DiscoveredSource) -> Option<String> {
        if state.status == SourceStatus::NotRunning && self.is_read_only(source) {
            Some("Select Connect Codex to set up a shared App Server.".into())
        } else {
            None
        }
    }
}

pub(crate) struct ProductRegistry {
    extensions: HashMap<&'static str, Arc<dyn ProductExtension>>,
    dsh: Arc<DshProduct>,
}

impl ProductRegistry {
    pub(crate) fn new() -> Self {
        let dsh = Arc::new(DshProduct::new(None));
        let mut registry = Self {
            extensions: HashMap::new(),
            dsh: dsh.clone(),
        };
        registry.register(dsh);
        registry.register(Arc::new(CodexProduct));
        registry
    }

    fn register(&mut self, extension: Arc<dyn ProductExtension>) {
        self.extensions.insert(extension.product_key(), extension);
    }

    pub(crate) fn set_dsh(&self, adapter: Option<Arc<whalerein_hub_dsh::DshAdapter>>) {
        self.dsh.set_adapter(adapter);
    }

    pub(crate) fn dsh(&self) -> Option<Arc<whalerein_hub_dsh::DshAdapter>> {
        self.dsh.adapter()
    }

    pub(crate) fn get(&self, product: &str) -> Option<&dyn ProductExtension> {
        self.extensions.get(product).map(Arc::as_ref)
    }

    pub(crate) fn requires_live_discovery(&self, product: &str) -> bool {
        self.extensions
            .get(product)
            .is_some_and(|ext| ext.requires_live_discovery())
    }

    pub(crate) fn candidate_state(
        &self,
        product: &str,
        install: &InstallState,
        live: bool,
    ) -> SourceState {
        match self.extensions.get(product) {
            Some(ext) => ext.candidate_state(install, live),
            None => unsupported_state("This agent type is not supported yet."),
        }
    }

    pub(crate) fn owner_row_id(&self, source: &DiscoveredSource) -> String {
        match self.extensions.get(source.product_key.as_str()) {
            Some(ext) => ext.owner_row_id(source),
            None => source.candidate.registration_key.clone(),
        }
    }

    pub(crate) fn is_read_only(&self, source: &DiscoveredSource) -> bool {
        self.extensions
            .get(source.product_key.as_str())
            .is_some_and(|ext| ext.is_read_only(source))
    }

    pub(crate) fn detail_for(
        &self,
        state: &SourceState,
        source: Option<&DiscoveredSource>,
    ) -> Option<String> {
        if let Some(source) = source {
            if let Some(ext) = self.extensions.get(source.product_key.as_str()) {
                if let Some(override_detail) = ext.detail_override(state, source) {
                    return Some(override_detail);
                }
            }
        }
        state.detail.map(str::to_string)
    }

    pub(crate) fn restart_detail(&self, product: &str) -> &'static str {
        self.extensions
            .get(product)
            .map(|ext| ext.restart_detail())
            .unwrap_or("Quit and reopen this agent to finish setup. Restarting WhaleRein Hub is not enough.")
    }
}

impl Default for ProductRegistry {
    fn default() -> Self {
        Self::new()
    }
}
