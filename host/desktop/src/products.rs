//! Product-specific tray presentation and setup extensions.
//!
//! `host/hub` stays completely product-agnostic. Any product-specific status
//! mapping, row enrichment, pre-enable health gating, or installation hook
//! needed by the tray UI lives behind [`ProductExtension`] here, keeping
//! `commands.rs` free of per-product branches when new Agent products are added.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use whalerein_hub::{DiscoveredSource, HubError, InstallState};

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

    fn detail_override(&self, _state: &SourceState, _source: &DiscoveredSource) -> Option<String> {
        None
    }

    /// Owner-facing copy for an attach failure the product can explain.
    ///
    /// A generic "authorization failed" leaves the owner with nothing to do; a
    /// product that knows its own sign-in flow should name the command.
    fn attach_failure_detail(
        &self,
        _error: &HubError,
        _source: &DiscoveredSource,
    ) -> Option<String> {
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
            // A live DSH process denied by the adapter engine is not an
            // unsupported installation: it is a running profile whose health
            // enrichment reports the exact state (`conflict`, `restart`,
            // `update`, or `unhealthy`) and its detail. Keep the fallback
            // neutral instead of claiming DSH cannot run here.
            InstallState::Unsupported if live => SourceState {
                status: SourceStatus::Unsupported,
                remote_enabled: false,
                can_toggle: false,
                detail: None,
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
                    || app_server.state == whalerein_hub_app_server::AppServerState::Ready;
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
            .is_some_and(|app_server| {
                app_server.state != whalerein_hub_app_server::AppServerState::Ready
            })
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

/// OpenCode support: one App Server plugin file shared by every workspace plus
/// a per-workspace Agent profile derived by the plugin itself.
struct OpencodeProduct {
    adapter: RwLock<Option<Arc<whalerein_hub_opencode::OpencodeAdapter>>>,
}

impl OpencodeProduct {
    fn new(adapter: Option<Arc<whalerein_hub_opencode::OpencodeAdapter>>) -> Self {
        Self {
            adapter: RwLock::new(adapter),
        }
    }

    fn set_adapter(&self, adapter: Option<Arc<whalerein_hub_opencode::OpencodeAdapter>>) {
        *self
            .adapter
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = adapter;
    }

    fn adapter(&self) -> Option<Arc<whalerein_hub_opencode::OpencodeAdapter>> {
        self.adapter
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

#[async_trait]
impl ProductExtension for OpencodeProduct {
    fn product_key(&self) -> &'static str {
        "opencode"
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
            // The App Server plugin is a global file, so its setup candidate
            // exists without any live OpenCode window.
            InstallState::InstalledWithoutPlugin => SourceState {
                status: SourceStatus::NeedsSetup,
                remote_enabled: false,
                can_toggle: true,
                detail: Some("Set up @whalerein/opencode-app-server for OpenCode."),
            },
            // Same rule as DSH: a live OpenCode process fenced because it
            // still runs a stale plugin is described by its App Server health
            // (`restart`/`unhealthy`), not as an unsupported installation.
            InstallState::Unsupported if live => SourceState {
                status: SourceStatus::Unsupported,
                remote_enabled: false,
                can_toggle: false,
                detail: None,
            },
            InstallState::Unsupported => {
                unsupported_state("This OpenCode installation is not supported.")
            }
            InstallState::NotInstalled => {
                unsupported_state("OpenCode is not installed on this device.")
            }
        }
    }

    fn owner_row_id(&self, source: &DiscoveredSource) -> String {
        if !source.candidate.agent_key.is_empty() {
            format!("opencode-profile:{}", source.candidate.agent_key)
        } else {
            source.candidate.registration_key.clone()
        }
    }

    fn restart_detail(&self) -> &'static str {
        "Quit and reopen OpenCode to finish setup. Restarting WhaleRein Hub is not enough."
    }

    // A product-owned setup candidate exists while OpenCode is closed, so the
    // row must not wait for a live window before it can be shown.
    fn requires_live_discovery(&self) -> bool {
        false
    }

    async fn enrich_rows(&self, rows: &mut [(&DiscoveredSource, &mut SourceView)]) {
        let Some(opencode) = self.adapter() else {
            return;
        };
        let candidates: Vec<_> = rows.iter().map(|(source, _)| &source.candidate).collect();
        let Some(health) = opencode.app_server_healths(&candidates).await else {
            return;
        };
        for ((_, row), health) in rows.iter_mut().zip(health) {
            row.app_server = health;
            if let Some(app_server) = &row.app_server {
                row.can_toggle = row.remote_enabled
                    || app_server.state == whalerein_hub_app_server::AppServerState::Ready;
            }
        }
    }

    async fn check_ready_to_enable(&self, source: &DiscoveredSource) -> Result<(), String> {
        let Some(opencode) = self.adapter() else {
            return Ok(());
        };
        if opencode
            .app_server_health(&source.candidate)
            .await
            .is_some_and(|app_server| {
                app_server.state != whalerein_hub_app_server::AppServerState::Ready
            })
        {
            return Err(
                "Get the OpenCode App Server ready before turning on remote control.".into(),
            );
        }
        Ok(())
    }

    async fn prepare_for_enable(&self, source: &DiscoveredSource) -> SetupPreparation {
        if source.candidate.install == InstallState::Installed {
            return SetupPreparation::Ready;
        }
        let Some(opencode) = self.adapter() else {
            return SetupPreparation::Failed(
                "the OpenCode adapter is not available in this build".to_string(),
            );
        };
        let restart_required = match opencode.install_candidate_plugin(&source.candidate).await {
            whalerein_hub_opencode::InstallOutcome::Installed { restart_required } => {
                restart_required
            }
            whalerein_hub_opencode::InstallOutcome::AlreadyInstalled => false,
            whalerein_hub_opencode::InstallOutcome::Unsupported { detail }
            | whalerein_hub_opencode::InstallOutcome::Failed { detail } => {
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

/// Agent Client Protocol support.
///
/// Every configured ACP agent (the built-in Antigravity preset and any owner
/// entry from `acp-agents.json`) is a plain remote-control switch: the adapter
/// starts the agent lazily on enable and reaps it on disable. There is no App
/// Server plugin to install and nothing to restart.
struct AcpProduct;

#[async_trait]
impl ProductExtension for AcpProduct {
    fn product_key(&self) -> &'static str {
        "acp"
    }

    fn candidate_state(&self, install: &InstallState, _live: bool) -> SourceState {
        match install {
            InstallState::Installed => off_state(),
            InstallState::NotInstalled => SourceState {
                status: SourceStatus::NeedsSetup,
                remote_enabled: false,
                can_toggle: false,
                detail: Some("Install Antigravity or configure an ACP agent to set up this agent."),
            },
            InstallState::Unsupported => {
                unsupported_state("This ACP agent is not supported on this device.")
            }
            InstallState::InstalledWithoutPlugin => {
                unsupported_state("This ACP agent is not supported.")
            }
        }
    }

    fn owner_row_id(&self, source: &DiscoveredSource) -> String {
        if !source.candidate.agent_key.is_empty() {
            format!("acp-profile:{}", source.candidate.agent_key)
        } else {
            source.candidate.registration_key.clone()
        }
    }

    // ACP agents are discovered from the filesystem, so no live runtime is
    // required before the row can be shown.
    fn requires_live_discovery(&self) -> bool {
        false
    }

    /// ACP agents keep their own login state, so the only thing the Hub can do
    /// is tell the owner how to sign in. Antigravity names its CLI; any other
    /// configured agent is named by its own label.
    fn attach_failure_detail(&self, error: &HubError, source: &DiscoveredSource) -> Option<String> {
        if !matches!(error, HubError::SourceUnauthorized) {
            return None;
        }
        let label = source.candidate.label.trim();
        let is_antigravity = [label, source.candidate.profile.as_str()]
            .iter()
            .any(|value| value.to_ascii_lowercase().contains("antigravity"));
        Some(if is_antigravity {
            "Sign in to Antigravity first (`agy auth login` or `agy acp --login`).".to_string()
        } else {
            let label = if label.is_empty() {
                "this agent"
            } else {
                label
            };
            format!("Sign in to {label} first, then enable remote control again.")
        })
    }
}

struct CodexProduct;

/// Shown when Codex is installed but its home directory has not been created
/// yet, i.e. the user has never signed in. The Hub never reads credentials;
/// the missing directory is the only signal it needs.
const CODEX_LOGIN_DETAIL: &str = "Sign in to Codex before turning on remote control: run `codex login` in a terminal or sign in to Codex Desktop.";

#[async_trait]
impl ProductExtension for CodexProduct {
    fn product_key(&self) -> &'static str {
        "codex"
    }

    fn candidate_state(&self, install: &InstallState, _live: bool) -> SourceState {
        match install {
            // The adapter lazily starts `codex app-server` on demand, so an
            // installed Codex is always a plain switch: `off` until the owner
            // turns it on, exactly like every other product.
            InstallState::Installed => off_state(),
            InstallState::NotInstalled | InstallState::Unsupported => SourceState {
                status: SourceStatus::NeedsSetup,
                remote_enabled: false,
                can_toggle: false,
                detail: Some("Install a compatible Codex App Server to set up this agent."),
            },
            InstallState::InstalledWithoutPlugin => {
                unsupported_state("This Codex installation is not supported.")
            }
        }
    }

    fn detail_override(&self, _state: &SourceState, source: &DiscoveredSource) -> Option<String> {
        if source.candidate.install != InstallState::Installed {
            return None;
        }
        let locator = source.candidate.locator.as_deref()?;
        if std::path::Path::new(locator).is_dir() {
            return None;
        }
        Some(CODEX_LOGIN_DETAIL.to_string())
    }
}

pub(crate) struct ProductRegistry {
    extensions: HashMap<&'static str, Arc<dyn ProductExtension>>,
    dsh: Arc<DshProduct>,
    opencode: Arc<OpencodeProduct>,
}

impl ProductRegistry {
    pub(crate) fn new() -> Self {
        let dsh = Arc::new(DshProduct::new(None));
        let opencode = Arc::new(OpencodeProduct::new(None));
        let mut registry = Self {
            extensions: HashMap::new(),
            dsh: dsh.clone(),
            opencode: opencode.clone(),
        };
        registry.register(dsh);
        registry.register(opencode);
        registry.register(Arc::new(AcpProduct));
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

    pub(crate) fn set_opencode(
        &self,
        adapter: Option<Arc<whalerein_hub_opencode::OpencodeAdapter>>,
    ) {
        self.opencode.set_adapter(adapter);
    }

    pub(crate) fn opencode(&self) -> Option<Arc<whalerein_hub_opencode::OpencodeAdapter>> {
        self.opencode.adapter()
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

#[cfg(test)]
mod tests {
    use super::*;
    use whalerein_hub::{AgentCandidate, EndpointRef, StoreKind};

    fn source(
        product: &str,
        store: StoreKind,
        install: InstallState,
        live: bool,
    ) -> DiscoveredSource {
        DiscoveredSource {
            product_key: product.to_string(),
            can_start: false,
            candidate: AgentCandidate {
                product: product.to_string(),
                agent_key: format!("{product}-agent"),
                profile: "web".to_string(),
                locator: None,
                display_hint: "Web".to_string(),
                instance_id: None,
                registration_key: format!("{product}-registration"),
                label: format!("{product} · web"),
                endpoint: EndpointRef {
                    fingerprint: "fingerprint".to_string(),
                    descriptor: String::new(),
                },
                store,
                install,
                live,
            },
        }
    }

    fn row() -> SourceView {
        SourceView {
            id: "row".to_string(),
            product: "dsh".to_string(),
            label: "DSH".to_string(),
            agent_id: None,
            profile: None,
            clients: 0,
            conflict: false,
            status: "off".to_string(),
            remote_enabled: false,
            can_toggle: false,
            detail: None,
            capabilities: Vec::new(),
            app_server: None,
        }
    }

    fn dsh_adapter() -> Arc<whalerein_hub_dsh::DshAdapter> {
        let home = tempfile::tempdir().unwrap().keep();
        let bundle = tempfile::tempdir().unwrap().keep();
        Arc::new(
            whalerein_hub_dsh::DshAdapter::new(
                whalerein_hub_dsh::DshConfig::new(bundle).with_dsh_home(home),
            )
            .expect("dsh adapter"),
        )
    }

    fn opencode_adapter() -> Arc<whalerein_hub_opencode::OpencodeAdapter> {
        let home = tempfile::tempdir().unwrap().keep();
        Arc::new(
            whalerein_hub_opencode::OpencodeAdapter::new(
                whalerein_hub_opencode::config(bundle_dir()).with_product_home(home),
            )
            .expect("opencode adapter"),
        )
    }

    /// A bundle directory holding the single-file plugin with its metadata
    /// marker, which the file-copy installer parses for the installed version.
    fn bundle_dir() -> std::path::PathBuf {
        let bundle = tempfile::tempdir().unwrap().keep();
        std::fs::write(
            bundle.join("whalerein-opencode-app-server.mjs"),
            crate::test_support::opencode_plugin_source(),
        )
        .unwrap();
        bundle
    }

    #[test]
    fn dsh_states_cover_every_install_shape() {
        let dsh = DshProduct::new(None);
        let ready = dsh.candidate_state(&InstallState::Installed, true);
        assert_eq!(ready.status, SourceStatus::Off);
        assert!(ready.can_toggle);
        let restart = dsh.candidate_state(&InstallState::Installed, false);
        assert_eq!(restart.status, SourceStatus::NeedsRestart);
        assert_eq!(restart.detail, Some(dsh.restart_detail()));
        assert!(dsh.restart_detail().contains("DSH profile"));
        assert!(dsh.requires_live_discovery());
        assert_eq!(dsh.product_key(), "dsh");
        assert_eq!(dsh.setup_menu(), ("share", "Install plugin…"));
        for (install, status, toggle) in [
            (
                InstallState::InstalledWithoutPlugin,
                SourceStatus::NeedsSetup,
                true,
            ),
            (InstallState::Unsupported, SourceStatus::Unsupported, false),
            (InstallState::NotInstalled, SourceStatus::Unsupported, false),
        ] {
            let state = dsh.candidate_state(&install, false);
            assert_eq!(state.status, status, "{install:?}");
            assert_eq!(state.can_toggle, toggle, "{install:?}");
            assert!(!state.remote_enabled);
        }
    }

    #[test]
    fn dsh_owner_rows_prefer_the_durable_agent_key() {
        let dsh = DshProduct::new(None);
        let mut candidate = source("dsh", StoreKind::Isolated, InstallState::Installed, true);
        assert_eq!(dsh.owner_row_id(&candidate), "dsh-profile:dsh-agent");
        candidate.candidate.agent_key.clear();
        assert_eq!(dsh.owner_row_id(&candidate), "dsh-registration");
        assert!(dsh.detail_override(&off_state(), &candidate).is_none());
    }

    #[test]
    fn opencode_states_cover_every_install_shape() {
        let opencode = OpencodeProduct::new(None);
        let ready = opencode.candidate_state(&InstallState::Installed, true);
        assert_eq!(ready.status, SourceStatus::Off);
        assert!(ready.can_toggle);
        assert!(!ready.remote_enabled);
        assert_eq!(ready.detail, None);

        let restart = opencode.candidate_state(&InstallState::Installed, false);
        assert_eq!(restart.status, SourceStatus::NeedsRestart);
        assert!(!restart.can_toggle);
        assert_eq!(restart.detail, Some(opencode.restart_detail()));
        assert_eq!(
            opencode.restart_detail(),
            "Quit and reopen OpenCode to finish setup. Restarting WhaleRein Hub is not enough."
        );

        // The App Server plugin is product-owned, so its setup row exists
        // without a live OpenCode window.
        for live in [true, false] {
            let setup = opencode.candidate_state(&InstallState::InstalledWithoutPlugin, live);
            assert_eq!(setup.status, SourceStatus::NeedsSetup, "live: {live}");
            assert!(setup.can_toggle, "live: {live}");
            assert_eq!(
                setup.detail,
                Some("Set up @whalerein/opencode-app-server for OpenCode.")
            );
        }

        let unsupported = opencode.candidate_state(&InstallState::Unsupported, false);
        assert_eq!(unsupported.status, SourceStatus::Unsupported);
        assert!(!unsupported.can_toggle);
        assert_eq!(
            unsupported.detail,
            Some("This OpenCode installation is not supported.")
        );
        let missing = opencode.candidate_state(&InstallState::NotInstalled, false);
        assert_eq!(missing.status, SourceStatus::Unsupported);
        assert!(!missing.can_toggle);
        assert_eq!(
            missing.detail,
            Some("OpenCode is not installed on this device.")
        );

        assert_eq!(opencode.product_key(), "opencode");
        assert_eq!(opencode.setup_menu(), ("share", "Install plugin…"));
        assert!(!opencode.requires_live_discovery());
    }

    #[test]
    fn opencode_owner_rows_prefer_the_durable_agent_key() {
        let opencode = OpencodeProduct::new(None);
        let mut candidate = source(
            "opencode",
            StoreKind::Isolated,
            InstallState::Installed,
            true,
        );
        assert_eq!(
            opencode.owner_row_id(&candidate),
            "opencode-profile:opencode-agent"
        );
        candidate.candidate.agent_key.clear();
        assert_eq!(opencode.owner_row_id(&candidate), "opencode-registration");
        assert!(opencode.detail_override(&off_state(), &candidate).is_none());
    }

    #[test]
    fn acp_is_a_plain_lazy_toggle_with_no_plugin_setup() {
        let acp = AcpProduct;
        assert_eq!(acp.product_key(), "acp");
        assert!(!acp.requires_live_discovery());
        // ACP agents carry no App Server plugin, so the row never offers one.
        assert_eq!(acp.setup_menu(), ("share", "Install plugin…"));

        for live in [true, false] {
            let state = acp.candidate_state(&InstallState::Installed, live);
            assert_eq!(state.status, SourceStatus::Off, "live: {live}");
            assert!(state.can_toggle, "live: {live}");
            assert!(!state.remote_enabled);
            assert_eq!(state.detail, None);
        }

        let missing = acp.candidate_state(&InstallState::NotInstalled, false);
        assert_eq!(missing.status, SourceStatus::NeedsSetup);
        assert!(!missing.can_toggle);
        assert_eq!(
            missing.detail,
            Some("Install Antigravity or configure an ACP agent to set up this agent.")
        );

        let unsupported = acp.candidate_state(&InstallState::Unsupported, false);
        assert_eq!(unsupported.status, SourceStatus::Unsupported);
        assert!(!unsupported.can_toggle);
        assert_eq!(
            unsupported.detail,
            Some("This ACP agent is not supported on this device.")
        );
        let plugin_missing = acp.candidate_state(&InstallState::InstalledWithoutPlugin, true);
        assert_eq!(plugin_missing.status, SourceStatus::Unsupported);
        assert_eq!(
            plugin_missing.detail,
            Some("This ACP agent is not supported.")
        );

        // The durable profile key names the row so a re-attached runtime maps
        // back to the same owner row.
        let mut candidate = source("acp", StoreKind::Isolated, InstallState::Installed, false);
        assert_eq!(acp.owner_row_id(&candidate), "acp-profile:acp-agent");
        assert!(acp.detail_override(&off_state(), &candidate).is_none());
        candidate.candidate.agent_key.clear();
        assert_eq!(acp.owner_row_id(&candidate), "acp-registration");
    }

    #[test]
    fn acp_explains_a_signed_out_agent_instead_of_a_generic_failure() {
        let acp = AcpProduct;
        let mut antigravity = source("acp", StoreKind::Isolated, InstallState::Installed, false);
        antigravity.candidate.label = "Antigravity".to_string();
        antigravity.candidate.profile = "Antigravity".to_string();
        assert_eq!(
            acp.attach_failure_detail(&HubError::SourceUnauthorized, &antigravity)
                .as_deref(),
            Some("Sign in to Antigravity first (`agy auth login` or `agy acp --login`).")
        );

        let mut custom = antigravity.clone();
        custom.candidate.label = "Gemini CLI".to_string();
        custom.candidate.profile = "Gemini CLI".to_string();
        assert_eq!(
            acp.attach_failure_detail(&HubError::SourceUnauthorized, &custom)
                .as_deref(),
            Some("Sign in to Gemini CLI first, then enable remote control again.")
        );

        // Every other failure keeps the Hub's own message: only a missing
        // sign-in is something this product can explain.
        for error in [
            HubError::Adapter("transport".into()),
            HubError::Unsupported,
            HubError::SessionNotFound,
        ] {
            assert!(
                acp.attach_failure_detail(&error, &antigravity).is_none(),
                "{error:?}"
            );
        }
    }

    #[test]
    fn codex_is_a_plain_toggle_with_a_login_hint() {
        let codex = CodexProduct;
        assert_eq!(codex.product_key(), "codex");
        // Codex uses the default setup menu; there is no connect flow anymore.
        assert_eq!(codex.setup_menu(), ("share", "Install plugin…"));

        // An installed Codex is a standard switch whether or not the adapter
        // already holds a live App Server connection.
        for live in [true, false] {
            let state = codex.candidate_state(&InstallState::Installed, live);
            assert_eq!(state.status, SourceStatus::Off, "live: {live}");
            assert!(state.can_toggle, "live: {live}");
            assert!(!state.remote_enabled);
            assert_eq!(state.detail, None);
        }

        // A missing Codex home means the user never signed in. The hint points
        // at `codex login` without ever reading credential files.
        let home = tempfile::tempdir().unwrap();
        let installed = source("codex", StoreKind::Isolated, InstallState::Installed, false);
        let dormant = codex.candidate_state(&InstallState::Installed, false);
        assert_eq!(codex.detail_override(&dormant, &installed), None);

        let mut missing = installed.clone();
        missing.candidate.locator = Some(home.path().join("missing-home").to_string_lossy().into());
        assert_eq!(
            codex.detail_override(&dormant, &missing).as_deref(),
            Some(CODEX_LOGIN_DETAIL)
        );

        let mut initialized = installed.clone();
        initialized.candidate.locator = Some(home.path().to_string_lossy().into());
        assert_eq!(codex.detail_override(&dormant, &initialized), None);

        let mut not_installed = missing.clone();
        not_installed.candidate.install = InstallState::Unsupported;
        assert_eq!(codex.detail_override(&dormant, &not_installed), None);

        for install in [InstallState::NotInstalled, InstallState::Unsupported] {
            let state = codex.candidate_state(&install, false);
            assert_eq!(state.status, SourceStatus::NeedsSetup);
            assert!(!state.can_toggle);
            assert_eq!(
                state.detail,
                Some("Install a compatible Codex App Server to set up this agent.")
            );
        }
        let plugin_missing = codex.candidate_state(&InstallState::InstalledWithoutPlugin, true);
        assert_eq!(plugin_missing.status, SourceStatus::Unsupported);
        assert_eq!(
            plugin_missing.detail,
            Some("This Codex installation is not supported.")
        );
        assert!(!codex.requires_live_discovery());
    }

    #[test]
    fn registry_projects_known_and_unknown_products() {
        let registry = ProductRegistry::new();
        let codex = source("codex", StoreKind::Isolated, InstallState::Installed, true);
        let unknown = source("other", StoreKind::Isolated, InstallState::Installed, true);
        assert_eq!(registry.get("codex").unwrap().product_key(), "codex");
        assert!(registry.get("missing").is_none());
        assert!(registry.requires_live_discovery("dsh"));
        assert!(!registry.requires_live_discovery("codex"));
        assert!(!registry.requires_live_discovery("missing"));
        assert_eq!(registry.owner_row_id(&codex), "codex-registration");
        assert_eq!(registry.owner_row_id(&unknown), "other-registration");
        assert_eq!(
            registry
                .candidate_state("missing", &InstallState::Installed, true)
                .detail,
            Some("This agent type is not supported yet.")
        );
        assert_eq!(
            registry.restart_detail("missing"),
            "Quit and reopen this agent to finish setup. Restarting WhaleRein Hub is not enough."
        );
        assert!(registry.restart_detail("dsh").contains("DSH profile"));

        let state = registered_state_for_test(SourceStatus::NotRunning, false);
        assert_eq!(
            registry.detail_for(&state, None),
            Some("Start this agent first.".to_string())
        );
        assert_eq!(
            registry.detail_for(&state, Some(&codex)),
            Some("Start this agent first.".to_string())
        );
        let mut missing_home = source("codex", StoreKind::Isolated, InstallState::Installed, false);
        missing_home.candidate.locator = Some("/definitely/missing/codex-home".to_string());
        assert_eq!(
            registry.detail_for(&state, Some(&missing_home)),
            Some(CODEX_LOGIN_DETAIL.to_string())
        );
        assert_eq!(
            registry.detail_for(&state, Some(&unknown)),
            Some("Start this agent first.".to_string())
        );
    }

    fn registered_state_for_test(status: SourceStatus, remote_enabled: bool) -> SourceState {
        SourceState {
            status,
            remote_enabled,
            can_toggle: false,
            detail: Some("Start this agent first."),
        }
    }

    #[test]
    fn registry_installs_and_clears_the_dsh_adapter() {
        let registry = ProductRegistry::new();
        assert!(registry.dsh().is_none());
        let adapter = dsh_adapter();
        registry.set_dsh(Some(Arc::clone(&adapter)));
        assert!(registry.dsh().is_some());
        registry.set_dsh(None);
        assert!(registry.dsh().is_none());
        assert_eq!(
            ProductRegistry::default().get("dsh").unwrap().product_key(),
            "dsh"
        );
    }

    #[test]
    fn registry_installs_and_clears_the_opencode_adapter() {
        let registry = ProductRegistry::new();
        assert!(registry.opencode().is_none());
        let adapter = opencode_adapter();
        registry.set_opencode(Some(Arc::clone(&adapter)));
        assert!(registry.opencode().is_some());
        registry.set_opencode(None);
        assert!(registry.opencode().is_none());
        assert_eq!(
            ProductRegistry::default()
                .get("opencode")
                .unwrap()
                .product_key(),
            "opencode"
        );
        assert!(!registry.requires_live_discovery("opencode"));
        let setup =
            registry.candidate_state("opencode", &InstallState::InstalledWithoutPlugin, false);
        assert_eq!(setup.status, SourceStatus::NeedsSetup);
        assert!(!setup.remote_enabled);
        assert!(setup.can_toggle);
        assert_eq!(
            setup.detail,
            Some("Set up @whalerein/opencode-app-server for OpenCode.")
        );
    }

    #[tokio::test]
    async fn dsh_adapter_paths_degrade_without_a_bundle() {
        let dsh = DshProduct::new(None);
        let candidate = source("dsh", StoreKind::Isolated, InstallState::Installed, true);
        assert!(dsh.check_ready_to_enable(&candidate).await.is_ok());
        assert!(matches!(
            dsh.prepare_for_enable(&candidate).await,
            SetupPreparation::Ready
        ));
        let not_installed = source(
            "dsh",
            StoreKind::Isolated,
            InstallState::InstalledWithoutPlugin,
            true,
        );
        assert!(matches!(
            dsh.prepare_for_enable(&not_installed).await,
            SetupPreparation::Failed(detail) if detail.contains("not available in this build")
        ));

        let dsh = DshProduct::new(Some(dsh_adapter()));
        let mut row = row();
        let mut rows: Vec<(&DiscoveredSource, &mut SourceView)> = vec![(&candidate, &mut row)];
        dsh.enrich_rows(&mut rows).await;
        assert_eq!(row.app_server, None);
        assert!(!row.can_toggle);
        assert!(dsh.check_ready_to_enable(&candidate).await.is_ok());
        assert!(matches!(
            dsh.prepare_for_enable(&not_installed).await,
            SetupPreparation::Failed(detail) if detail.contains("profile is unavailable")
        ));
        let mut rows: Vec<(&DiscoveredSource, &mut SourceView)> = Vec::new();
        dsh.enrich_rows(&mut rows).await;
    }

    #[tokio::test]
    async fn opencode_adapter_paths_degrade_without_a_bundle() {
        let opencode = OpencodeProduct::new(None);
        let candidate = source(
            "opencode",
            StoreKind::Isolated,
            InstallState::Installed,
            true,
        );
        assert!(opencode.check_ready_to_enable(&candidate).await.is_ok());
        assert!(matches!(
            opencode.prepare_for_enable(&candidate).await,
            SetupPreparation::Ready
        ));
        let not_installed = source(
            "opencode",
            StoreKind::Isolated,
            InstallState::InstalledWithoutPlugin,
            true,
        );
        assert!(matches!(
            opencode.prepare_for_enable(&not_installed).await,
            SetupPreparation::Failed(detail) if detail.contains("not available in this build")
        ));

        let opencode = OpencodeProduct::new(Some(opencode_adapter()));
        let mut row = row();
        let mut rows: Vec<(&DiscoveredSource, &mut SourceView)> = vec![(&candidate, &mut row)];
        opencode.enrich_rows(&mut rows).await;
        assert!(row
            .app_server
            .as_ref()
            .is_none_or(|health| health.state != whalerein_hub_app_server::AppServerState::Ready));
        assert!(!row.can_toggle);
        assert!(opencode.check_ready_to_enable(&candidate).await.is_ok());
        // A candidate without a locator cannot resolve an install target.
        assert!(matches!(
            opencode.prepare_for_enable(&not_installed).await,
            SetupPreparation::Failed(detail) if detail.contains("profile is unavailable")
        ));
        let mut rows: Vec<(&DiscoveredSource, &mut SourceView)> = Vec::new();
        opencode.enrich_rows(&mut rows).await;
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn opencode_prepare_installs_the_bundled_plugin_and_requires_a_restart() {
        // The file-copy installer requires the product binary to be present.
        let _guard = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap().keep();
        let binary = tempfile::tempdir().unwrap().keep().join("opencode");
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();
        std::env::set_var(whalerein_hub_opencode::spec::OPENCODE_BIN_ENV, &binary);
        let adapter = Arc::new(
            whalerein_hub_opencode::OpencodeAdapter::new(
                whalerein_hub_opencode::config(bundle_dir()).with_product_home(home.clone()),
            )
            .expect("opencode adapter"),
        );
        let opencode = OpencodeProduct::new(Some(adapter));
        let mut candidate = source(
            "opencode",
            StoreKind::Isolated,
            InstallState::InstalledWithoutPlugin,
            false,
        );
        candidate.candidate.agent_key.clear();
        candidate.candidate.registration_key = "opencode-setup".into();
        candidate.candidate.profile = "workspace".into();
        candidate.candidate.locator = Some(home.to_string_lossy().into_owned());

        let first = opencode.prepare_for_enable(&candidate).await;
        // A second preparation finds the installed file current and, because
        // the candidate is not live, still asks for a restart.
        let second = opencode.prepare_for_enable(&candidate).await;
        // A live window that already loaded the plugin only needs rediscovery.
        let mut live = candidate.clone();
        live.candidate.live = true;
        let third = opencode.prepare_for_enable(&live).await;
        std::env::remove_var(whalerein_hub_opencode::spec::OPENCODE_BIN_ENV);

        assert!(matches!(first, SetupPreparation::NeedsRestart));
        assert!(matches!(second, SetupPreparation::NeedsRestart));
        assert!(matches!(third, SetupPreparation::Rediscover));
    }
}

#[cfg(test)]
mod default_extension_tests {
    use super::*;
    use whalerein_hub::{AgentCandidate, EndpointRef, StoreKind};

    struct Minimal;

    #[async_trait]
    impl ProductExtension for Minimal {
        fn product_key(&self) -> &'static str {
            "minimal"
        }

        fn candidate_state(&self, _install: &InstallState, _live: bool) -> SourceState {
            off_state()
        }
    }

    fn source() -> DiscoveredSource {
        DiscoveredSource {
            product_key: "minimal".to_string(),
            can_start: false,
            candidate: AgentCandidate {
                product: "minimal".to_string(),
                agent_key: "agent".to_string(),
                profile: "web".to_string(),
                locator: None,
                display_hint: "Web".to_string(),
                instance_id: None,
                registration_key: "registration".to_string(),
                label: "Minimal".to_string(),
                endpoint: EndpointRef {
                    fingerprint: "fingerprint".to_string(),
                    descriptor: String::new(),
                },
                store: StoreKind::Isolated,
                install: InstallState::Installed,
                live: true,
            },
        }
    }

    /// Minimal v1 DSH App Server peer for the source-view projection test.
    #[cfg(unix)]
    struct FakeDesktopDshPeer {
        base: tempfile::TempDir,
        home: std::path::PathBuf,
        profile: std::path::PathBuf,
        run: std::path::PathBuf,
        server: tokio::task::JoinHandle<()>,
    }

    #[cfg(unix)]
    impl Drop for FakeDesktopDshPeer {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    #[cfg(unix)]
    async fn start_desktop_dsh_peer(server_version: &str) -> FakeDesktopDshPeer {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        const PROFILE_ID: &str = "11111111111111111111111111111111";
        const INCARNATION: &str = "22222222222222222222222222222222";

        let base = tempfile::Builder::new()
            .prefix("wr-dsh-ui-")
            .tempdir_in("/tmp")
            .unwrap();
        let home = base.path().join("home");
        let profile = home.join("profiles").join("work");
        std::fs::create_dir_all(&profile).unwrap();
        let home = home.canonicalize().unwrap();
        let profile = profile.canonicalize().unwrap();
        let run = base.path().join("run");
        std::fs::create_dir(&run).unwrap();
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = run.join("s.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let hello = serde_json::json!({
            "protocol_version": 1,
            "server_version": server_version,
            "product": "dsh",
            "display_name": "DSH",
            "projection": "whalerein/app-server/v1",
            "profile": "work",
            "profile_id": PROFILE_ID,
            "profile_dir": profile,
            "home_dir": home,
            "incarnation_id": INCARNATION,
            "product_version": "0.3.0",
            "capabilities": [
                "session.list", "session.state", "session.send", "queue.read",
                "queue.update", "session.create"
            ],
            "features": {
                "live_text": false, "live_reasoning": false, "tool_activity": false,
                "conversation_notices": false, "attachments": false
            }
        });
        let server = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let hello = hello.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = tokio::io::split(socket);
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let request: serde_json::Value = match serde_json::from_str(&line) {
                            Ok(value) => value,
                            Err(_) => break,
                        };
                        let method = request["method"].as_str().unwrap_or_default();
                        let result = match method {
                            "initialize" => hello.clone(),
                            "ping" => {
                                serde_json::json!({"ok": true, "incarnation_id": INCARNATION})
                            }
                            "session.list" => serde_json::json!({"items": [], "complete": true}),
                            "session.state" => serde_json::json!({
                                "state": {"active": true, "running": false, "phase": "idle"}
                            }),
                            _ => serde_json::json!({"ok": true}),
                        };
                        let frame = serde_json::json!({
                            "jsonrpc": "2.0", "id": request["id"], "result": result
                        });
                        if writer
                            .write_all(format!("{frame}\n").as_bytes())
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });
        FakeDesktopDshPeer {
            base,
            home,
            profile,
            run,
            server,
        }
    }

    /// Project desktop control rows exactly like `source_views_from_discovery`
    /// does: build views from `Hub::discover()` output, then enrich each
    /// product batch with its App Server health.
    #[cfg(unix)]
    async fn project_desktop_rows(
        hub: &whalerein_hub::Hub,
        products: &ProductRegistry,
    ) -> Vec<SourceView> {
        use whalerein_hub::DiscoveredSource;

        let discovered: Vec<DiscoveredSource> = hub.discover().await.unwrap();
        let mut rows = crate::commands::build_views_with(products, &discovered, &[], |_| None);
        let mut batches: std::collections::BTreeMap<
            &str,
            Vec<(&DiscoveredSource, &mut SourceView)>,
        > = std::collections::BTreeMap::new();
        for row in &mut rows {
            if let Some(source) = discovered
                .iter()
                .find(|source| products.owner_row_id(source) == row.id)
            {
                batches
                    .entry(source.product_key.as_str())
                    .or_default()
                    .push((source, row));
            }
        }
        for (product, mut batch) in batches {
            if let Some(extension) = products.get(product) {
                extension.enrich_rows(&mut batch).await;
            }
        }
        rows
    }

    /// The desktop Settings rows consume only `Hub::discover()` + enrichment.
    /// A live DSH process in `Conflict` (repairable) or post-repair `Restart`
    /// must produce a row whose `app_server` carries that state and Repair
    /// action, without claiming the live installation is unsupported.
    #[cfg(unix)]
    #[tokio::test]
    async fn source_view_projects_live_dsh_conflict_and_restart_health() {
        use sha2::{Digest, Sha256};
        use whalerein_hub::{AuthorityId, Hub, HubConfig, ServiceMode};
        use whalerein_hub_app_server::AppServerState;

        const INCARNATION: &str = "22222222222222222222222222222222";

        // The adapter is pinned to this temporary DSH home, so ambient DSH
        // state on the developer machine cannot leak into the projection.
        let peer = start_desktop_dsh_peer("0.1.0").await;
        let profile_dir = peer.profile.clone();
        let manifest_dir = profile_dir
            .join("node_modules")
            .join("@whalerein/dsh-app-server");
        std::fs::create_dir_all(&manifest_dir).unwrap();
        std::fs::write(
            manifest_dir.join("package.json"),
            r#"{"name":"@whalerein/dsh-app-server","version":"0.1.0","dshAppServerProtocol":1}"#,
        )
        .unwrap();
        let legacy = profile_dir
            .join("node_modules")
            .join("@whalerein/hub-dsh-bridge");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(
            legacy.join("package.json"),
            r#"{"name":"@whalerein/hub-dsh-bridge"}"#,
        )
        .unwrap();

        let cache = peer.base.path().join("cache");
        let mut config = whalerein_hub_dsh::DshConfig::new(peer.base.path().join("bundle"))
            .with_dsh_home(&peer.home);
        config.bundle_cache = Some(cache.clone());
        let adapter = Arc::new(
            whalerein_hub_dsh::DshAdapter::with_runtime(config, Some(peer.run.clone())).unwrap(),
        );
        let state = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(state.path())).unwrap();
        hub.set_authority(
            AuthorityId::parse("cloud:acct:ws").unwrap(),
            ServiceMode::Cloud,
        )
        .unwrap();
        hub.register_adapter(adapter.clone()).unwrap();
        let products = ProductRegistry::new();
        products.set_dsh(Some(adapter.clone()));

        // Live dual-plugin conflict: row visible with Conflict health/Repair.
        let rows = project_desktop_rows(&hub, &products).await;
        assert_eq!(
            rows.len(),
            1,
            "live conflict row must reach Settings: {rows:?}"
        );
        let row = &rows[0];
        assert_eq!(row.product, "dsh");
        assert_eq!(row.agent_id, None);
        let health = row
            .app_server
            .as_ref()
            .expect("App Server health enrichment");
        assert_eq!(health.state, AppServerState::Conflict, "{health:?}");
        assert!(
            health.repairable,
            "Conflict must stay repairable: {health:?}"
        );
        assert!(
            health
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("Both DSH plugins")),
            "{health:?}"
        );
        assert_eq!(
            row.detail, None,
            "a live conflict row must not claim the installation is unsupported: {row:?}"
        );
        assert!(!row.can_toggle);
        for row in &rows {
            assert!(!row.status.eq("unsupported") || row.app_server.is_some());
        }

        // Post-repair: legacy package removed, old incarnation fenced.
        std::fs::remove_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        let digest = Sha256::digest(profile_dir.as_os_str().as_encoded_bytes());
        let marker = cache.join(format!("restart-{}", hex::encode(digest)));
        std::fs::write(&marker, INCARNATION).unwrap();
        let rows = project_desktop_rows(&hub, &products).await;
        assert_eq!(
            rows.len(),
            1,
            "live restart row must reach Settings: {rows:?}"
        );
        let row = &rows[0];
        let health = row
            .app_server
            .as_ref()
            .expect("App Server health enrichment");
        assert_eq!(health.state, AppServerState::Restart, "{health:?}");
        assert!(!health.repairable);
        assert_eq!(
            row.detail, None,
            "a live post-repair Restart row must not claim the installation is unsupported: {row:?}"
        );
        assert_eq!(row.status, "unsupported");
    }

    #[tokio::test]
    async fn extension_defaults_are_conservative() {
        let extension = Minimal;
        let source = source();
        assert_eq!(extension.setup_menu(), ("share", "Install plugin…"));
        assert_eq!(extension.owner_row_id(&source), "registration");
        assert!(extension.detail_override(&off_state(), &source).is_none());
        assert!(extension.restart_detail().contains("Quit and reopen"));
        assert!(!extension.requires_live_discovery());
        let mut rows: Vec<(&DiscoveredSource, &mut SourceView)> = Vec::new();
        extension.enrich_rows(&mut rows).await;
        assert!(extension.check_ready_to_enable(&source).await.is_ok());
        assert!(matches!(
            extension.prepare_for_enable(&source).await,
            SetupPreparation::Ready
        ));
    }
}
