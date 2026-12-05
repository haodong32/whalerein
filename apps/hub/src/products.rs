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

#[cfg(test)]
mod tests {
    use super::*;
    use whalerein_hub::{AgentCandidate, EndpointRef};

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
            read_only: false,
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
        assert!(!dsh.is_read_only(&candidate));
        assert!(dsh.detail_override(&off_state(), &candidate).is_none());
    }

    #[test]
    fn codex_states_and_read_only_shared_profiles() {
        let codex = CodexProduct;
        assert_eq!(codex.product_key(), "codex");
        assert_eq!(codex.setup_menu(), ("connect", "Connect…"));
        let isolated = source("codex", StoreKind::Isolated, InstallState::Installed, true);
        let shared = source(
            "codex",
            StoreKind::Shared {
                store_id: "store".to_string(),
                opt_in: true,
            },
            InstallState::Installed,
            false,
        );
        assert!(!codex.is_read_only(&isolated));
        assert!(codex.is_read_only(&shared));

        let running = codex.candidate_state(&InstallState::Installed, true);
        assert_eq!(running.status, SourceStatus::Off);
        assert!(running.can_toggle);
        let dormant = codex.candidate_state(&InstallState::Installed, false);
        assert_eq!(dormant.status, SourceStatus::NotRunning);
        assert_eq!(
            codex.detail_override(&dormant, &shared).as_deref(),
            Some("Select Connect Codex to set up a shared App Server.")
        );
        assert_eq!(codex.detail_override(&dormant, &isolated), None);
        assert_eq!(codex.detail_override(&running, &shared), None);
        for install in [InstallState::NotInstalled, InstallState::Unsupported] {
            let state = codex.candidate_state(&install, false);
            assert_eq!(state.status, SourceStatus::NeedsSetup);
            assert!(!state.can_toggle);
        }
        let plugin_missing = codex.candidate_state(&InstallState::InstalledWithoutPlugin, true);
        assert_eq!(plugin_missing.status, SourceStatus::Unsupported);
        assert_eq!(
            plugin_missing.detail,
            Some("This Codex installation is not supported.")
        );
        assert!(!codex.requires_live_discovery());
        assert!(!codex.is_read_only(&isolated));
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
        assert!(!registry.is_read_only(&codex));
        assert!(!registry.is_read_only(&unknown));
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
        let shared = source(
            "codex",
            StoreKind::Shared {
                store_id: "store".to_string(),
                opt_in: true,
            },
            InstallState::Installed,
            false,
        );
        assert_eq!(
            registry.detail_for(&state, Some(&shared)),
            Some("Select Connect Codex to set up a shared App Server.".to_string())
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
}

#[cfg(test)]
mod default_extension_tests {
    use super::*;
    use whalerein_hub::{AgentCandidate, EndpointRef};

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

    #[tokio::test]
    async fn extension_defaults_are_conservative() {
        let extension = Minimal;
        let source = source();
        assert_eq!(extension.setup_menu(), ("share", "Install plugin…"));
        assert_eq!(extension.owner_row_id(&source), "registration");
        assert!(!extension.is_read_only(&source));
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
