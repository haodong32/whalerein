//! DSH discovery, installation status and verified attachment.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use sha2::{Digest, Sha256};
use whalerein_hub::{
    AdapterError, AgentAdapter, AgentCandidate, AttachedInstance, EndpointRef, InstallState,
    InstanceIdentity, StoreKind,
};

use crate::connection::DshConnection;
use crate::discovery::{connect, instances, Instance};
use crate::installer::{
    installed_app_server, previous_plugin_installed, InstallOutcome, PluginInstaller, ProcessRunner,
};
use crate::paths::{
    canonical_profile_path, offline_profile_id, profile_dir, resolve_dsh_home, runtime_dir,
    valid_profile_name, BUNDLE_VERSION,
};

#[derive(Clone, Debug)]
pub struct DshConfig {
    pub dsh_home: Option<PathBuf>,
    pub bundle_cache: Option<PathBuf>,
    pub bundle_dir: PathBuf,
    pub dsh_bin: String,
}

impl DshConfig {
    pub fn new(bundle_dir: impl Into<PathBuf>) -> Self {
        Self {
            dsh_home: None,
            bundle_cache: None,
            bundle_dir: bundle_dir.into(),
            dsh_bin: "dsh".into(),
        }
    }

    pub fn with_dsh_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.dsh_home = Some(home.into());
        self
    }

    pub fn with_dsh_bin(mut self, bin: impl Into<String>) -> Self {
        self.dsh_bin = bin.into();
        self
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AppServerState {
    Missing,
    Update,
    Restart,
    Unhealthy,
    Conflict,
    Ready,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppServerHealth {
    pub state: AppServerState,
    pub bundled_version: &'static str,
    pub installed_version: Option<String>,
    pub running_version: Option<String>,
    pub detail: Option<&'static str>,
    pub repairable: bool,
}

pub struct DshAdapter {
    config: DshConfig,
    home: PathBuf,
    runtime: Option<PathBuf>,
    install_lock: tokio::sync::Mutex<()>,
}

impl DshAdapter {
    pub fn new(config: DshConfig) -> Result<Self, AdapterError> {
        Self::with_runtime(config, runtime_dir())
    }

    pub(crate) fn with_runtime(
        config: DshConfig,
        runtime: Option<PathBuf>,
    ) -> Result<Self, AdapterError> {
        let home = resolve_dsh_home(config.dsh_home.as_deref())
            .ok_or_else(|| AdapterError::Internal("DSH home could not be resolved".into()))?;
        let home = canonical_profile_path(&home).unwrap_or(home);
        Ok(Self {
            config,
            home,
            runtime,
            install_lock: tokio::sync::Mutex::new(()),
        })
    }

    async fn active(&self) -> Result<Vec<Instance>, AdapterError> {
        let mut active = instances(self.runtime.as_deref()).await?;
        if self.config.dsh_home.is_some() {
            active.retain(|instance| {
                instance.hello.dsh_home == self.home
                    || canonical_profile_path(&instance.hello.dsh_home)
                        .ok()
                        .as_ref()
                        == Some(&self.home)
            });
        }
        Ok(active)
    }

    fn installer(&self, home: &Path) -> PluginInstaller {
        PluginInstaller::new(
            home.into(),
            self.config.bundle_dir.clone(),
            self.config.bundle_cache.clone(),
            self.config.dsh_bin.clone(),
            Arc::new(ProcessRunner),
        )
    }

    pub async fn install_plugin(&self, profile: &str) -> InstallOutcome {
        if !valid_profile_name(profile) {
            return InstallOutcome::Unsupported {
                detail: "Invalid DSH profile name.".into(),
            };
        }
        self.install_for(&self.home, profile, false).await
    }

    pub async fn uninstall_plugin(&self, profile: &str) -> Result<(), String> {
        let _slot = self.install_lock.lock().await;
        self.installer(&self.home).uninstall(profile).await
    }

    pub async fn install_candidate_plugin(&self, candidate: &AgentCandidate) -> InstallOutcome {
        match self.candidate_home(candidate).await {
            Ok(home) => self.install_for(&home, &candidate.profile, false).await,
            Err(detail) => InstallOutcome::Failed { detail },
        }
    }

    pub async fn apply_bundled_app_server(
        &self,
        candidate: &AgentCandidate,
    ) -> Result<bool, String> {
        let home = self.candidate_home(candidate).await?;
        let health = self
            .app_server_health(candidate)
            .await
            .ok_or("The DSH profile is unavailable.")?;
        let repair = match health.state {
            AppServerState::Missing | AppServerState::Update => false,
            AppServerState::Conflict if health.repairable => false,
            AppServerState::Unhealthy if health.repairable => true,
            _ => return Err("This DSH profile does not need App Server setup right now.".into()),
        };
        match self.install_for(&home, &candidate.profile, repair).await {
            InstallOutcome::Installed { restart_required } => Ok(restart_required),
            InstallOutcome::AlreadyInstalled => Ok(false),
            InstallOutcome::Failed { detail } | InstallOutcome::Unsupported { detail } => {
                Err(detail)
            }
        }
    }

    async fn install_for(&self, home: &Path, profile: &str, repair: bool) -> InstallOutcome {
        let Ok(_slot) = self.install_lock.try_lock() else {
            return InstallOutcome::Failed {
                detail: "Another DSH App Server installation is in progress.".into(),
            };
        };
        let profile_path = profile_dir(home, profile);
        let installer = self.installer(home);
        if let Ok(profile_path) = canonical_profile_path(&profile_path) {
            let active = match self.active().await {
                Ok(active) => active,
                Err(error) => {
                    return InstallOutcome::Failed {
                        detail: error.to_string(),
                    }
                }
            };
            let current: Vec<_> = active
                .iter()
                .filter(|instance| instance.hello.profile_dir == profile_path)
                .map(|instance| instance.hello.incarnation_id.as_str())
                .collect();
            // Removing the legacy package from disk cannot unload a hook from
            // an existing process. Fence the exact incarnations before removal.
            if !current.is_empty()
                && previous_plugin_installed(&profile_path)
                && self.require_restart(&profile_path, &current).is_err()
            {
                return InstallOutcome::Failed {
                    detail: "Quit the affected DSH profile before repairing its App Server installation.".into(),
                };
            }
        }
        installer.install(profile, repair).await
    }

    async fn candidate_home(&self, candidate: &AgentCandidate) -> Result<PathBuf, String> {
        if candidate.product != "dsh" || !valid_profile_name(&candidate.profile) {
            return Err("The DSH profile is unavailable.".into());
        }
        let locator = candidate
            .locator
            .as_deref()
            .map(Path::new)
            .ok_or("The DSH profile is unavailable.")?;
        if locator == profile_dir(&self.home, &candidate.profile) {
            return Ok(self.home.clone());
        }
        let active = self.active().await.map_err(|error| error.to_string())?;
        let instance = active.iter().find(|instance| {
            instance.endpoint == candidate.endpoint.descriptor
                && instance.hello.profile == candidate.profile
                && instance.hello.profile_dir == locator
        });
        let Some(instance) = instance else {
            return Err("The DSH profile is unavailable.".into());
        };
        let home = &instance.hello.dsh_home;
        if canonical_profile_path(&profile_dir(home, &candidate.profile))
            .ok()
            .as_deref()
            == Some(locator)
        {
            Ok(home.clone())
        } else {
            Err("Use the DSH plugin manager for this profile's custom directory.".into())
        }
    }

    pub async fn app_server_health(&self, candidate: &AgentCandidate) -> Option<AppServerHealth> {
        let active = self.active().await.ok()?;
        self.health_from_active(candidate, &active)
    }

    /// Project a list refresh from one set of App Server handshakes.
    pub async fn app_server_healths(
        &self,
        candidates: &[&AgentCandidate],
    ) -> Option<Vec<Option<AppServerHealth>>> {
        let active = self.active().await.ok()?;
        Some(
            candidates
                .iter()
                .map(|candidate| self.health_from_active(candidate, &active))
                .collect(),
        )
    }

    fn health_from_active(
        &self,
        candidate: &AgentCandidate,
        active: &[Instance],
    ) -> Option<AppServerHealth> {
        let profile = Path::new(candidate.locator.as_deref()?);
        let installed = installed_app_server(profile);
        let matching: Vec<_> = active
            .iter()
            .filter(|instance| {
                instance.hello.profile_dir == profile
                    || instance.hello.profile_id == candidate.agent_key
            })
            .collect();
        let running = matching.first();
        let previous = previous_plugin_installed(profile);
        let (state, detail, repairable) = if previous && (installed.is_some() || running.is_some())
        {
            (
                AppServerState::Conflict,
                Some("Both DSH plugins are installed. Repair this profile and restart DSH."),
                true,
            )
        } else if matching.len() > 1 {
            (
                AppServerState::Conflict,
                Some("Quit the duplicate DSH processes for this profile."),
                false,
            )
        } else if running
            .is_some_and(|instance| self.restart_required(profile, &instance.hello.incarnation_id))
        {
            (AppServerState::Restart, None, false)
        } else if running.is_some_and(|instance| instance.hello.supports("session.list")) {
            (AppServerState::Ready, None, false)
        } else if running.is_some() {
            (
                AppServerState::Unhealthy,
                Some("The DSH App Server does not expose session inventory."),
                false,
            )
        } else if let Some(installed) = &installed {
            if installed.version.is_none() {
                (
                    AppServerState::Unhealthy,
                    Some("DSH App Server package files could not be resolved."),
                    true,
                )
            } else if !installed.compatible {
                (AppServerState::Update, None, true)
            } else {
                (AppServerState::Restart, None, false)
            }
        } else {
            (AppServerState::Missing, None, true)
        };
        Some(AppServerHealth {
            state,
            bundled_version: BUNDLE_VERSION,
            installed_version: installed.and_then(|item| item.version),
            running_version: running.map(|instance| instance.hello.server_version.clone()),
            detail,
            repairable,
        })
    }

    fn restart_marker(&self, profile: &Path) -> Option<PathBuf> {
        let hash = Sha256::digest(profile.as_os_str().as_encoded_bytes());
        self.config
            .bundle_cache
            .as_ref()
            .map(|cache| cache.join(format!("restart-{}", hex::encode(hash))))
    }

    fn require_restart(&self, profile: &Path, incarnations: &[&str]) -> std::io::Result<()> {
        use std::io::Write;
        let marker = self
            .restart_marker(profile)
            .ok_or_else(|| std::io::Error::other("DSH App Server cache unavailable"))?;
        let cache = marker.parent().expect("marker is in cache");
        std::fs::create_dir_all(cache)?;
        let mut file = tempfile::NamedTempFile::new_in(cache)?;
        file.write_all(incarnations.join("\n").as_bytes())?;
        file.persist(marker)?;
        Ok(())
    }

    fn restart_required(&self, profile: &Path, incarnation: &str) -> bool {
        marked_for_restart(self.restart_marker(profile).as_deref(), incarnation)
    }

    fn runtime_candidate(&self, instance: &Instance) -> AgentCandidate {
        let hello = &instance.hello;
        let denied = previous_plugin_installed(&hello.profile_dir)
            || self.restart_required(&hello.profile_dir, &hello.incarnation_id)
            || !hello.supports("session.list");
        candidate(
            &hello.profile,
            &hello.profile_dir,
            &hello.profile_id,
            Some(&hello.incarnation_id),
            &instance.endpoint,
            if denied {
                InstallState::Unsupported
            } else {
                InstallState::Installed
            },
        )
    }
}

#[async_trait]
impl AgentAdapter for DshAdapter {
    fn product_key(&self) -> &'static str {
        "dsh"
    }

    fn display_name(&self) -> &'static str {
        "DSH"
    }

    fn endpoint_label(&self) -> Option<&'static str> {
        Some("DSH bridge")
    }

    async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
        let active = self.active().await?;
        let mut candidates: Vec<_> = active
            .iter()
            .map(|instance| self.runtime_candidate(instance))
            .collect();
        let active_paths: BTreeSet<_> = active
            .iter()
            .map(|instance| &instance.hello.profile_dir)
            .collect();
        if let Ok(profiles) = std::fs::read_dir(self.home.join("profiles")) {
            for entry in profiles.flatten() {
                let name = entry.file_name();
                let Some(profile) = name.to_str().filter(|name| valid_profile_name(name)) else {
                    continue;
                };
                if !entry.path().is_dir() {
                    continue;
                }
                let path = canonical_profile_path(&entry.path()).unwrap_or_else(|_| entry.path());
                if active_paths.contains(&path) {
                    continue;
                }
                let install = if installed_app_server(&path).is_some() {
                    InstallState::Installed
                } else {
                    InstallState::InstalledWithoutPlugin
                };
                candidates.push(candidate(
                    profile,
                    &path,
                    &offline_profile_id(&path).unwrap_or_default(),
                    None,
                    "",
                    install,
                ));
            }
        }
        candidates.sort_by(|left, right| {
            left.label
                .cmp(&right.label)
                .then(left.endpoint.fingerprint.cmp(&right.endpoint.fingerprint))
        });
        Ok(candidates)
    }

    async fn attach(&self, candidate: &AgentCandidate) -> Result<AttachedInstance, AdapterError> {
        let runtime = self.runtime.as_ref().ok_or(AdapterError::Unsupported)?;
        let instance = connect(runtime, &candidate.endpoint.descriptor).await?;
        if self.config.dsh_home.is_some()
            && canonical_profile_path(&instance.hello.dsh_home)
                .ok()
                .as_ref()
                != Some(&self.home)
        {
            return Err(AdapterError::AttachmentRejected(
                "DSH App Server home is outside the configured scope".into(),
            ));
        }
        let current = self.runtime_candidate(&instance);
        if current != *candidate || current.install != InstallState::Installed {
            return Err(AdapterError::AttachmentRejected(
                "DSH App Server identity, installation or capabilities changed".into(),
            ));
        }
        let identity = InstanceIdentity {
            product_key: current.product,
            registration: current.registration_key,
            incarnation: instance.hello.incarnation_id.clone(),
            label: current.label,
            store: current.store,
        };
        let capabilities = instance.hello.operations();
        let features = instance.hello.source_features();
        let profile = instance.hello.profile_dir.clone();
        let marker = self.restart_marker(&profile);
        let incarnation = identity.incarnation.clone();
        instance.rpc.fence_installation(move || {
            !previous_plugin_installed(&profile)
                && !marked_for_restart(marker.as_deref(), &incarnation)
        });
        instance.rpc.start_heartbeat(identity.incarnation.clone());
        Ok(AttachedInstance {
            connection: Arc::new(DshConnection::new(
                identity.clone(),
                capabilities.clone(),
                instance,
            )),
            identity,
            capabilities,
            features,
        })
    }
}

fn marked_for_restart(marker: Option<&Path>, incarnation: &str) -> bool {
    marker
        .and_then(|marker| std::fs::read_to_string(marker).ok())
        .is_some_and(|blocked| blocked.lines().any(|id| id == incarnation))
}

fn candidate(
    profile: &str,
    path: &Path,
    profile_id: &str,
    incarnation: Option<&str>,
    endpoint: &str,
    install: InstallState,
) -> AgentCandidate {
    let mut fingerprint = Sha256::new();
    fingerprint.update(path.as_os_str().as_encoded_bytes());
    fingerprint.update([0]);
    fingerprint.update(endpoint);
    AgentCandidate {
        product: "dsh".into(),
        agent_key: profile_id.into(),
        profile: profile.into(),
        locator: path.to_str().map(str::to_owned),
        display_hint: profile.into(),
        instance_id: incarnation.map(str::to_owned),
        registration_key: profile_id.into(),
        label: format!("DSH · {profile}"),
        endpoint: EndpointRef {
            fingerprint: hex::encode(fingerprint.finalize()),
            descriptor: endpoint.into(),
        },
        store: StoreKind::Isolated,
        install,
        live: incarnation.is_some(),
    }
}
