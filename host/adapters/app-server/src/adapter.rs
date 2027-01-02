//! Product discovery, installation status and verified attachment.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::Serialize;
use sha2::{Digest, Sha256};
use whalerein_hub::{
    AdapterError, AgentAdapter, AgentCandidate, AttachedInstance, EndpointRef, InstallState,
    InstanceIdentity, StoreKind,
};

use crate::connection::AppServerConnection;
use crate::discovery::{connect_any, instances, Instance};
use crate::installer::{
    installed_app_server, installed_file_plugin, previous_plugin_installed, InstallOutcome,
    PluginInstaller, ProcessRunner,
};
use crate::paths::{
    canonical_profile_path, legacy_runtime_dirs, offline_profile_id, profile_dir,
    resolve_product_home, runtime_dir, valid_profile_name,
};
use crate::spec::{InstallStrategy, ProductSpec, SetupCandidate};

#[derive(Clone, Debug)]
pub struct AppServerConfig {
    pub spec: &'static ProductSpec,
    pub product_home: Option<PathBuf>,
    pub bundle_cache: Option<PathBuf>,
    /// Optional Hub-owned directory for persisting restart-fence markers across
    /// Hub restarts without polluting the product's own plugin directory.
    pub restart_marker_dir: Option<PathBuf>,
    pub bundle_dir: PathBuf,
    pub product_bin: String,
    /// Wall-clock deadline for one product plugin-manager command (`add` or
    /// `remove`). A running command that exceeds it is terminated with its
    /// whole process group and reported as a failed install instead of
    /// leaving the Settings action stuck in `Working…`.
    pub command_timeout: Duration,
}

impl AppServerConfig {
    pub fn new(spec: &'static ProductSpec, bundle_dir: impl Into<PathBuf>) -> Self {
        Self {
            spec,
            product_home: None,
            bundle_cache: None,
            restart_marker_dir: None,
            bundle_dir: bundle_dir.into(),
            product_bin: spec.executable.into(),
            command_timeout: DEFAULT_COMMAND_TIMEOUT,
        }
    }

    pub fn with_product_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.product_home = Some(home.into());
        self
    }

    pub fn with_restart_marker_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.restart_marker_dir = Some(dir.into());
        self
    }

    pub fn with_product_bin(mut self, bin: impl Into<String>) -> Self {
        self.product_bin = bin.into();
        self
    }

    /// Override the plugin-manager command deadline. Production keeps the
    /// generous default; tests use a short deadline to prove bounded failure.
    pub fn with_command_timeout(mut self, timeout: Duration) -> Self {
        self.command_timeout = timeout;
        self
    }
}

/// Default deadline for one plugin-manager command. Package managers can
/// legitimately spend tens of seconds resolving or fetching, so the default is
/// generous; it only needs to be finite so a wedged child cannot hang the
/// Settings action and the installation lock forever.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AppServerState {
    Missing,
    Update,
    Restart,
    Unhealthy,
    Conflict,
    /// The product cannot run on this platform/device, so no setup is possible.
    Unsupported,
    Ready,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppServerHealth {
    pub state: AppServerState,
    pub bundled_version: &'static str,
    pub installed_version: Option<String>,
    pub running_version: Option<String>,
    pub detail: Option<String>,
    pub repairable: bool,
}

/// A discovered candidate's identity for matching the immediately following
/// list enrichment against the pass that just handshook the live sockets.
#[derive(Clone, PartialEq, Eq)]
struct CandidateIdentity {
    agent_key: String,
    registration_key: String,
    endpoint_fingerprint: String,
    endpoint_descriptor: String,
    locator: Option<String>,
}

impl CandidateIdentity {
    fn of(candidate: &AgentCandidate) -> Self {
        Self {
            agent_key: candidate.agent_key.clone(),
            registration_key: candidate.registration_key.clone(),
            endpoint_fingerprint: candidate.endpoint.fingerprint.clone(),
            endpoint_descriptor: candidate.endpoint.descriptor.clone(),
            locator: candidate.locator.clone(),
        }
    }
}

/// One completed discovery pass, kept just long enough for the list
/// enrichment that follows it in the same `source_views` read.
struct DiscoveredActive {
    candidates: Vec<CandidateIdentity>,
    active: Vec<Instance>,
    at: Instant,
}

/// Live incarnations captured before a package-manager install runs so they
/// can be fenced once installation succeeds.
struct PendingFence {
    profile_path: PathBuf,
    incarnations: Vec<String>,
    write_marker: bool,
}

/// How long a discovery pass may feed list enrichment. `source_views` calls
/// `discover()` and then `app_server_healths()` immediately; a later health
/// read must probe freshly, and the cached pass is single-use.
const DISCOVERY_REUSE_WINDOW: Duration = Duration::from_secs(1);

pub struct AppServerAdapter {
    config: AppServerConfig,
    home: PathBuf,
    runtime: Option<PathBuf>,
    install_lock: tokio::sync::Mutex<()>,
    discovered_active: Mutex<Option<DiscoveredActive>>,
    /// Live incarnations fenced by an install, reinstall, or uninstall during
    /// this process lifetime. Backs the on-disk `restart_marker` so `FileCopy`
    /// and cache-less `PackageManager` configs fence reliably too.
    fenced_incarnations: Arc<Mutex<BTreeSet<String>>>,
}

impl AppServerAdapter {
    pub fn new(config: AppServerConfig) -> Result<Self, AdapterError> {
        let runtime = runtime_dir(config.spec);
        Self::with_runtime(config, runtime)
    }

    pub fn with_runtime(
        config: AppServerConfig,
        runtime: Option<PathBuf>,
    ) -> Result<Self, AdapterError> {
        let display = config.spec.display_name;
        let home =
            resolve_product_home(config.spec, config.product_home.as_deref()).ok_or_else(|| {
                AdapterError::Internal(format!("{display} home could not be resolved"))
            })?;
        let home = canonical_profile_path(&home).unwrap_or(home);
        Ok(Self {
            config,
            home,
            runtime,
            install_lock: tokio::sync::Mutex::new(()),
            discovered_active: Mutex::new(None),
            fenced_incarnations: Arc::new(Mutex::new(BTreeSet::new())),
        })
    }

    pub fn spec(&self) -> &'static ProductSpec {
        self.config.spec
    }

    fn runtime_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(runtime) = &self.runtime {
            dirs.push(runtime.clone());
        }
        for legacy in legacy_runtime_dirs(self.config.spec) {
            if !dirs.contains(&legacy) {
                dirs.push(legacy);
            }
        }
        dirs
    }

    async fn active(&self) -> Result<Vec<Instance>, AdapterError> {
        let spec = self.config.spec;
        let mut active = instances(spec, self.runtime.as_deref()).await?;
        for legacy in legacy_runtime_dirs(spec) {
            if Some(&legacy) == self.runtime.as_ref() {
                continue;
            }
            if let Ok(mut found) = instances(spec, Some(&legacy)).await {
                active.append(&mut found);
            }
        }
        if self.config.product_home.is_some() {
            active.retain(|instance| {
                instance.hello.home_dir == self.home
                    || canonical_profile_path(&instance.hello.home_dir)
                        .ok()
                        .as_ref()
                        == Some(&self.home)
            });
        }
        self.prune_fenced_incarnations(&active);
        Ok(active)
    }

    fn installer(&self, home: &Path) -> PluginInstaller {
        PluginInstaller::new(
            self.config.spec,
            home.into(),
            self.config.bundle_dir.clone(),
            self.config.bundle_cache.clone(),
            self.config.product_bin.clone(),
            Arc::new(ProcessRunner::new(
                self.config.spec,
                self.config.command_timeout,
            )),
        )
    }

    pub async fn install_plugin(&self, profile: &str) -> InstallOutcome {
        if !valid_profile_name(self.config.spec, profile) {
            return InstallOutcome::Unsupported {
                detail: format!("Invalid {} profile name.", self.config.spec.display_name),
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
        let spec = self.config.spec;
        let home = self.candidate_home(candidate).await?;
        let health = self
            .app_server_health(candidate)
            .await
            .ok_or_else(|| profile_unavailable(spec))?;
        let repair = match health.state {
            AppServerState::Missing | AppServerState::Update => false,
            AppServerState::Conflict if health.repairable => false,
            AppServerState::Unhealthy if health.repairable => true,
            AppServerState::Unsupported => {
                return Err(health.detail.unwrap_or_else(|| {
                    format!("{} is not supported on this device.", spec.display_name)
                }))
            }
            _ => {
                return Err(format!(
                    "This {} profile does not need App Server setup right now.",
                    spec.display_name
                ))
            }
        };
        match self.install_for(&home, &candidate.profile, repair).await {
            InstallOutcome::Installed { restart_required } => Ok(restart_required),
            InstallOutcome::AlreadyInstalled => Ok(false),
            InstallOutcome::Failed { detail } | InstallOutcome::Unsupported { detail } => {
                Err(detail)
            }
        }
    }

    /// Force-reinstall the bundled App Server plugin for an already-installed
    /// candidate. Running instances are fenced so the UI reports that the
    /// product must be restarted to load the fresh plugin.
    pub async fn reinstall_bundled_app_server(
        &self,
        candidate: &AgentCandidate,
    ) -> Result<bool, String> {
        let spec = self.config.spec;
        let home = self.candidate_home(candidate).await?;
        let health = self
            .app_server_health(candidate)
            .await
            .ok_or_else(|| profile_unavailable(spec))?;
        match health.state {
            AppServerState::Unsupported => {
                return Err(health.detail.unwrap_or_else(|| {
                    format!("{} is not supported on this device.", spec.display_name)
                }));
            }
            AppServerState::Missing => {
                return Err(format!(
                    "The {} App Server plugin is not installed yet.",
                    spec.display_name
                ));
            }
            AppServerState::Ready
            | AppServerState::Restart
            | AppServerState::Update
            | AppServerState::Unhealthy
            | AppServerState::Conflict => {}
        }
        match self.install_for(&home, &candidate.profile, true).await {
            InstallOutcome::Installed { restart_required } => Ok(restart_required),
            InstallOutcome::AlreadyInstalled => Ok(false),
            InstallOutcome::Failed { detail } | InstallOutcome::Unsupported { detail } => {
                Err(detail)
            }
        }
    }

    /// Remove the bundled App Server plugin for a candidate. Returns `true`
    /// when a live product process was already loaded with the plugin and
    /// needs a restart to finish unloading it.
    pub async fn uninstall_bundled_app_server(
        &self,
        candidate: &AgentCandidate,
    ) -> Result<bool, String> {
        let spec = self.config.spec;
        let home = self.candidate_home(candidate).await?;
        let health = self
            .app_server_health(candidate)
            .await
            .ok_or_else(|| profile_unavailable(spec))?;
        if health.state == AppServerState::Unsupported {
            return Err(health.detail.unwrap_or_else(|| {
                format!("{} is not supported on this device.", spec.display_name)
            }));
        }
        if health.state == AppServerState::Missing {
            return Ok(false);
        }
        let Ok(_slot) = self.install_lock.try_lock() else {
            return Err(format!(
                "Another {} App Server operation is in progress.",
                spec.display_name
            ));
        };
        let active = self.active().await.map_err(|error| error.to_string())?;
        let profile_path = profile_dir(spec, &home, &candidate.profile);
        let canonical_profile = canonical_profile_path(&profile_path).ok();
        let fenced: Vec<String> = match spec.install {
            InstallStrategy::FileCopy(_) => active
                .iter()
                .map(|instance| instance.hello.incarnation_id.clone())
                .collect(),
            InstallStrategy::PackageManager => canonical_profile
                .as_ref()
                .map(|canonical| {
                    active
                        .iter()
                        .filter(|instance| instance.hello.profile_dir == *canonical)
                        .map(|instance| instance.hello.incarnation_id.clone())
                        .collect()
                })
                .unwrap_or_default(),
        };
        let restart_required = !fenced.is_empty();
        self.installer(&home).uninstall(&candidate.profile).await?;
        if !fenced.is_empty() {
            let scope = match spec.install {
                InstallStrategy::FileCopy(_) => Some(self.home.as_path()),
                InstallStrategy::PackageManager => canonical_profile.as_deref(),
            };
            self.record_fenced_incarnations(scope, &fenced);
        }
        Ok(restart_required)
    }

    async fn install_for(&self, home: &Path, profile: &str, repair: bool) -> InstallOutcome {
        let spec = self.config.spec;
        let Ok(_slot) = self.install_lock.try_lock() else {
            return InstallOutcome::Failed {
                detail: format!(
                    "Another {} App Server installation is in progress.",
                    spec.display_name
                ),
            };
        };
        let profile_path = profile_dir(self.config.spec, home, profile);
        let installer = self.installer(home);
        if matches!(self.config.spec.install, InstallStrategy::FileCopy(_)) {
            let active = match self.active().await {
                Ok(active) => active,
                Err(error) => {
                    return InstallOutcome::Failed {
                        detail: error.to_string(),
                    }
                }
            };
            let bundled = (spec.bundle_version)();
            let fenced: Vec<String> = active
                .iter()
                .filter(|instance| repair || !live_current(instance, bundled))
                .map(|instance| instance.hello.incarnation_id.clone())
                .collect();
            let outcome = installer.install(profile, repair).await;
            if matches!(outcome, InstallOutcome::Installed { .. }) && !fenced.is_empty() {
                self.record_fenced_incarnations(Some(&self.home), &fenced);
            }
            return outcome;
        }
        let mut pending_fence: Option<PendingFence> = None;
        if let Ok(profile_path) = canonical_profile_path(&profile_path) {
            let active = match self.active().await {
                Ok(active) => active,
                Err(error) => {
                    return InstallOutcome::Failed {
                        detail: error.to_string(),
                    }
                }
            };
            let legacy_present = previous_plugin_installed(spec, &profile_path);
            let bundled = (spec.bundle_version)();
            // Removing the legacy package from disk cannot unload a hook from
            // an existing process, and installing an update/repair replaces
            // the plugin files while a live process may still run the old
            // version. Current-version processes are left unfenced so a
            // healthy or current live profile is not marked for restart by a
            // no-op install.
            let fenced: Vec<String> = active
                .iter()
                .filter(|instance| instance.hello.profile_dir == profile_path)
                .filter(|instance| repair || legacy_present || !live_current(instance, bundled))
                .map(|instance| instance.hello.incarnation_id.clone())
                .collect();
            // The marker is mandatory for legacy removal (the running hook
            // cannot be proven unloaded otherwise). For a stale running version
            // or explicit reinstall, fence only after installation succeeds so
            // a failed package-manager run does not brick a live incarnation.
            let marker_expected = legacy_present || self.restart_marker(&profile_path).is_some();
            if !fenced.is_empty()
                && legacy_present
                && self.require_restart(&profile_path, &fenced).is_err()
            {
                return InstallOutcome::Failed {
                    detail: format!(
                        "Quit the affected {} profile before repairing its App Server installation.",
                        spec.display_name
                    ),
                };
            }
            if !fenced.is_empty() {
                pending_fence = Some(PendingFence {
                    profile_path,
                    incarnations: fenced,
                    write_marker: marker_expected && !legacy_present,
                });
            }
        }
        let outcome = installer.install(profile, repair).await;
        if matches!(outcome, InstallOutcome::Installed { .. }) {
            if let Some(fence) = pending_fence {
                let scope = fence.write_marker.then_some(fence.profile_path.as_path());
                self.record_fenced_incarnations(scope, &fence.incarnations);
            }
        }
        outcome
    }

    async fn candidate_home(&self, candidate: &AgentCandidate) -> Result<PathBuf, String> {
        let spec = self.config.spec;
        if candidate.product != spec.product || !valid_profile_name(spec, &candidate.profile) {
            return Err(profile_unavailable(spec));
        }
        let locator = candidate
            .locator
            .as_deref()
            .map(Path::new)
            .ok_or_else(|| profile_unavailable(spec))?;
        if matches!(spec.install, InstallStrategy::FileCopy(_)) {
            // File-copy products install into their product home, which is also
            // the candidate locator.
            let same_home = locator == self.home
                || matches!(
                    (
                        canonical_profile_path(locator).ok(),
                        canonical_profile_path(&self.home).ok()
                    ),
                    (Some(locator), Some(home)) if locator == home
                );
            return if same_home {
                Ok(self.home.clone())
            } else {
                Err(profile_unavailable(spec))
            };
        }
        if locator == profile_dir(spec, &self.home, &candidate.profile) {
            return Ok(self.home.clone());
        }
        let active = self.active().await.map_err(|error| error.to_string())?;
        let instance = active.iter().find(|instance| {
            instance.endpoint == candidate.endpoint.descriptor
                && instance.hello.profile == candidate.profile
                && instance.hello.profile_dir == locator
        });
        let Some(instance) = instance else {
            return Err(profile_unavailable(spec));
        };
        let home = &instance.hello.home_dir;
        if canonical_profile_path(&profile_dir(spec, home, &candidate.profile))
            .ok()
            .as_deref()
            == Some(locator)
        {
            Ok(home.clone())
        } else {
            Err(format!(
                "Use the {} plugin manager for this profile's custom directory.",
                spec.display_name
            ))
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
        // `source_views` has just probed every live socket in `discover()`;
        // reuse that single-use pass for the list enrichment instead of
        // connecting and handshaking each socket a second time. A health read
        // with different candidates, or after the reuse window, probes freshly.
        let active = match self.take_recent_discovery(candidates) {
            Some(active) => active,
            None => self.active().await.ok()?,
        };
        Some(
            candidates
                .iter()
                .map(|candidate| self.health_from_active(candidate, &active))
                .collect(),
        )
    }

    /// Remember the live instances probed by `discover()` so the list
    /// enrichment that immediately follows can reuse them.
    fn remember_discovery(&self, candidates: &[AgentCandidate], active: Vec<Instance>) {
        *self
            .discovered_active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(DiscoveredActive {
            candidates: candidates.iter().map(CandidateIdentity::of).collect(),
            active,
            at: Instant::now(),
        });
    }

    /// Take the discovery pass for this exact candidate set when it is fresh
    /// and unconsumed. The pass is consumed so later health reads re-probe.
    fn take_recent_discovery(&self, candidates: &[&AgentCandidate]) -> Option<Vec<Instance>> {
        if candidates.is_empty() {
            return None;
        }
        let mut guard = self
            .discovered_active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let reusable = guard.as_ref().is_some_and(|discovered| {
            discovered.at.elapsed() <= DISCOVERY_REUSE_WINDOW
                && candidates.iter().all(|candidate| {
                    let identity = CandidateIdentity::of(candidate);
                    discovered.candidates.contains(&identity)
                })
        });
        if reusable {
            guard.take().map(|discovered| discovered.active)
        } else {
            None
        }
    }

    fn health_from_active(
        &self,
        candidate: &AgentCandidate,
        active: &[Instance],
    ) -> Option<AppServerHealth> {
        match self.config.spec.install {
            InstallStrategy::PackageManager => self.package_health_from_active(candidate, active),
            InstallStrategy::FileCopy(_) => self.file_health_from_active(candidate, active),
        }
    }

    fn package_health_from_active(
        &self,
        candidate: &AgentCandidate,
        active: &[Instance],
    ) -> Option<AppServerHealth> {
        let spec = self.config.spec;
        let display = spec.display_name;
        let profile = Path::new(candidate.locator.as_deref()?);
        let bundled = (spec.bundle_version)();
        let installed = installed_app_server(spec, profile);
        // The installed package is current only when its manifest names this
        // bundled package version (protocol compatibility is part of the same
        // check). Mirrors `current` in `file_health_from_active`.
        let current = installed.as_ref().is_some_and(|item| item.compatible);
        let matching: Vec<_> = active
            .iter()
            .filter(|instance| {
                instance.hello.profile_dir == profile
                    || instance.hello.profile_id == candidate.agent_key
            })
            .collect();
        let running = matching.first();
        let previous = previous_plugin_installed(spec, profile);
        let (state, detail, repairable) = if previous && (installed.is_some() || running.is_some())
        {
            (
                AppServerState::Conflict,
                Some(format!(
                    "Both {display} plugins are installed. Repair this profile and restart {display}."
                )),
                true,
            )
        } else if matching.len() > 1 {
            (
                AppServerState::Conflict,
                Some(format!(
                    "Quit the duplicate {display} processes for this profile."
                )),
                false,
            )
        } else if let Some(instance) = running {
            // A running process whose plugin was removed from disk must report
            // Missing (with a restart-to-unload hint) rather than Update or
            // Restart, so the user can either quit the product or reinstall.
            if installed.is_none() {
                (
                    AppServerState::Missing,
                    uninstall_restart_detail(display),
                    true,
                )
            } else if self.restart_required(profile, &instance.hello.incarnation_id) {
                // The live process is fenced after an install/repair; tell the
                // owner to restart it instead of leaving only the generic state.
                (AppServerState::Restart, restart_detail(display), false)
            } else if !instance.hello.supports(spec.ready_capability) {
                (
                    AppServerState::Unhealthy,
                    Some(format!(
                        "The {display} App Server does not expose session inventory."
                    )),
                    false,
                )
            } else if !current {
                (
                    AppServerState::Update,
                    update_detail(display, bundled),
                    true,
                )
            } else if !live_current(instance, bundled) {
                (AppServerState::Restart, restart_detail(display), false)
            } else {
                (AppServerState::Ready, None, false)
            }
        } else if let Some(installed) = &installed {
            if installed.version.is_none() {
                (
                    AppServerState::Unhealthy,
                    Some(format!(
                        "{display} App Server package files could not be resolved."
                    )),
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
            bundled_version: bundled,
            installed_version: installed.and_then(|item| item.version),
            running_version: running.map(|instance| instance.hello.server_version.clone()),
            detail,
            repairable,
        })
    }

    fn file_health_from_active(
        &self,
        candidate: &AgentCandidate,
        active: &[Instance],
    ) -> Option<AppServerHealth> {
        let spec = self.config.spec;
        let display = spec.display_name;
        let bundled = (spec.bundle_version)();
        let locator = Path::new(candidate.locator.as_deref()?);
        if locator != self.home
            && !matches!(
                (
                    canonical_profile_path(locator).ok(),
                    canonical_profile_path(&self.home).ok()
                ),
                (Some(locator), Some(home)) if locator == home
            )
        {
            return None;
        }
        let installed = installed_file_plugin(spec, &self.home);
        let installed_version = installed.as_ref().and_then(|item| item.version.clone());
        let current = installed_version.as_deref() == Some(bundled);
        let running = active.iter().find(|instance| {
            !candidate.agent_key.is_empty() && instance.hello.profile_id == candidate.agent_key
        });
        let (state, detail, repairable) = if !(spec.platform_supported)() {
            (
                AppServerState::Unsupported,
                Some(format!("{display} is not supported on this platform.")),
                false,
            )
        } else if let Some(instance) = running {
            if installed.is_none() {
                (
                    AppServerState::Missing,
                    uninstall_restart_detail(display),
                    true,
                )
            } else if self.restart_required(&self.home, &instance.hello.incarnation_id) {
                (AppServerState::Restart, restart_detail(display), false)
            } else if !instance.hello.supports(spec.ready_capability) {
                (
                    AppServerState::Unhealthy,
                    Some(format!(
                        "The {display} App Server does not expose session inventory."
                    )),
                    false,
                )
            } else if !current {
                (
                    AppServerState::Update,
                    update_detail(display, bundled),
                    true,
                )
            } else if !live_current(instance, bundled) {
                (AppServerState::Restart, restart_detail(display), false)
            } else {
                (AppServerState::Ready, None, false)
            }
        } else if !(spec.binary_available)() {
            (
                AppServerState::Unsupported,
                Some(format!("{display} is not installed on this device.")),
                false,
            )
        } else if installed.is_none() {
            (
                AppServerState::Missing,
                Some(format!("Install the {display} App Server plugin.")),
                true,
            )
        } else if !current {
            (
                AppServerState::Update,
                update_detail(display, bundled),
                true,
            )
        } else {
            (AppServerState::Restart, restart_detail(display), false)
        };
        Some(AppServerHealth {
            state,
            bundled_version: bundled,
            installed_version,
            running_version: running.and_then(running_version),
            detail,
            repairable,
        })
    }

    /// Reconcile the product-level setup hook with this adapter's home.
    ///
    /// The hook resolves the default product home. An explicit adapter home
    /// override wins (tests, packaged dev checkouts), and a hook that resolved a
    /// different home means the environment changed under the adapter, so the
    /// setup row is not offered.
    fn reconcile_setup(&self, setup: SetupCandidate) -> Option<SetupCandidate> {
        if self.config.product_home.is_some() {
            return Some(SetupCandidate {
                locator: self.home.clone(),
                ..setup
            });
        }
        let same_home = setup.locator == self.home
            || matches!(
                (
                    canonical_profile_path(&setup.locator).ok(),
                    canonical_profile_path(&self.home).ok()
                ),
                (Some(locator), Some(home)) if locator == home
            );
        same_home.then(|| SetupCandidate {
            locator: self.home.clone(),
            ..setup
        })
    }

    fn setup_install_state(&self) -> InstallState {
        let spec = self.config.spec;
        if !(spec.platform_supported)() {
            return InstallState::Unsupported;
        }
        if !(spec.binary_available)() {
            return InstallState::NotInstalled;
        }
        match installed_file_plugin(spec, &self.home) {
            Some(plugin) if plugin.version.as_deref() == Some((spec.bundle_version)()) => {
                InstallState::Installed
            }
            _ => InstallState::InstalledWithoutPlugin,
        }
    }

    fn setup_row(&self, setup: SetupCandidate) -> AgentCandidate {
        let spec = self.config.spec;
        let mut fingerprint = Sha256::new();
        fingerprint.update(self.home.as_os_str().as_encoded_bytes());
        fingerprint.update([0]);
        fingerprint.update(spec.product.as_bytes());
        AgentCandidate {
            product: spec.product.into(),
            agent_key: String::new(),
            profile: setup.profile,
            locator: Some(self.home.to_string_lossy().into_owned()),
            display_hint: setup.label.clone(),
            instance_id: None,
            // No attachment proof exists for a setup row (`agent_key` stays
            // empty, so Hub refuses to attach). The stable product-scoped value
            // gives presentation layers a deterministic fallback row id.
            registration_key: format!("{}-setup", spec.product),
            label: setup.label,
            endpoint: EndpointRef {
                fingerprint: hex::encode(fingerprint.finalize()),
                descriptor: String::new(),
            },
            store: StoreKind::Isolated,
            install: self.setup_install_state(),
            live: false,
        }
    }

    fn fence_scope<'a>(&'a self, profile_dir: &'a Path) -> &'a Path {
        match self.config.spec.install {
            InstallStrategy::PackageManager => profile_dir,
            InstallStrategy::FileCopy(_) => &self.home,
        }
    }

    fn prune_fenced_incarnations(&self, active: &[Instance]) {
        let mut guard = self
            .fenced_incarnations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_empty() {
            return;
        }
        let live: BTreeSet<&str> = active
            .iter()
            .map(|instance| instance.hello.incarnation_id.as_str())
            .collect();
        guard.retain(|incarnation| live.contains(incarnation.as_str()));
    }

    fn remember_fenced_incarnations(&self, incarnations: &[impl AsRef<str>]) {
        let mut guard = self
            .fenced_incarnations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for incarnation in incarnations {
            guard.insert(incarnation.as_ref().to_owned());
        }
    }

    fn record_fenced_incarnations(&self, scope: Option<&Path>, incarnations: &[impl AsRef<str>]) {
        self.remember_fenced_incarnations(incarnations);
        if let Some(scope) = scope {
            if self.restart_marker(scope).is_some() {
                let _ = self.require_restart(scope, incarnations);
            }
        }
    }

    fn restart_marker(&self, profile: &Path) -> Option<PathBuf> {
        let hash = Sha256::digest(profile.as_os_str().as_encoded_bytes());
        self.config
            .restart_marker_dir
            .as_ref()
            .or(self.config.bundle_cache.as_ref())
            .or_else(|| {
                matches!(self.config.spec.install, InstallStrategy::FileCopy(_))
                    .then_some(self.runtime.as_ref())
                    .flatten()
            })
            .map(|dir| {
                dir.join(format!(
                    "{}{}",
                    self.config.spec.install_hooks.restart_marker_prefix,
                    hex::encode(hash)
                ))
            })
    }

    fn require_restart(
        &self,
        profile: &Path,
        incarnations: &[impl AsRef<str>],
    ) -> std::io::Result<()> {
        use std::io::Write;
        let marker = self.restart_marker(profile).ok_or_else(|| {
            std::io::Error::other(format!(
                "{} App Server cache unavailable",
                self.config.spec.display_name
            ))
        })?;
        let dir = marker.parent().expect("marker has parent directory");
        let existed = dir.exists();
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        if !existed && self.runtime.as_deref() == Some(dir) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        let mut merged = BTreeSet::new();
        if let Ok(existing) = std::fs::read_to_string(&marker) {
            for line in existing
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
            {
                merged.insert(line.to_owned());
            }
        }
        for incarnation in incarnations {
            let id = incarnation.as_ref().trim();
            if !id.is_empty() {
                merged.insert(id.to_owned());
            }
        }
        let payload = merged.into_iter().collect::<Vec<_>>().join("\n");
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(payload.as_bytes())?;
        file.persist(marker)?;
        Ok(())
    }

    fn restart_required(&self, profile: &Path, incarnation: &str) -> bool {
        let in_memory = self
            .fenced_incarnations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(incarnation);
        in_memory || marked_for_restart(self.restart_marker(profile).as_deref(), incarnation)
    }

    fn runtime_candidate(&self, instance: &Instance) -> AgentCandidate {
        let spec = self.config.spec;
        let hello = &instance.hello;
        let scope = self.fence_scope(&hello.profile_dir);
        // A live process that predates the bundled plugin, or was fenced by an
        // install/reinstall/uninstall, must be updated or restarted before Hub
        // attaches it, even though it still answers.
        let denied = previous_plugin_installed(spec, &hello.profile_dir)
            || self.restart_required(scope, &hello.incarnation_id)
            || !hello.supports(spec.ready_capability)
            || !live_current(instance, (spec.bundle_version)());
        // File-copy products install once per installation, so their candidate
        // locator is the product home rather than the served profile directory.
        let locator = match spec.install {
            InstallStrategy::PackageManager => hello.profile_dir.as_path(),
            InstallStrategy::FileCopy(_) => self.home.as_path(),
        };
        candidate(
            spec,
            &hello.profile,
            locator,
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
impl AgentAdapter for AppServerAdapter {
    fn product_key(&self) -> &'static str {
        self.config.spec.product
    }

    fn display_name(&self) -> &'static str {
        self.config.spec.display_name
    }

    /// Keep setup rows visible when no runtime is available.
    ///
    /// Products without a setup hook (package-manager installs) keep the
    /// historical behaviour of hiding unavailable candidates.
    fn keep_unavailable_candidates(&self) -> bool {
        self.config.spec.setup_candidate.is_some()
    }

    fn endpoint_label(&self) -> Option<&'static str> {
        Some(self.config.spec.endpoint_label)
    }

    async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
        let spec = self.config.spec;
        let supported = (spec.platform_supported)();
        let mut active = self.active().await?;
        if !supported {
            // A platform-gated product must not surface a live runtime it
            // cannot support.
            active.clear();
        }
        let mut candidates: Vec<_> = active
            .iter()
            .map(|instance| self.runtime_candidate(instance))
            .collect();
        if supported && matches!(spec.install, InstallStrategy::PackageManager) {
            let active_paths: BTreeSet<_> = active
                .iter()
                .map(|instance| &instance.hello.profile_dir)
                .collect();
            if let Ok(profiles) = std::fs::read_dir(self.home.join(spec.profiles_dir)) {
                for entry in profiles.flatten() {
                    let name = entry.file_name();
                    let Some(profile) = name.to_str().filter(|name| valid_profile_name(spec, name))
                    else {
                        continue;
                    };
                    if !entry.path().is_dir() {
                        continue;
                    }
                    let path =
                        canonical_profile_path(&entry.path()).unwrap_or_else(|_| entry.path());
                    if active_paths.contains(&path) {
                        continue;
                    }
                    let install = if installed_app_server(spec, &path).is_some() {
                        InstallState::Installed
                    } else {
                        InstallState::InstalledWithoutPlugin
                    };
                    candidates.push(candidate(
                        spec,
                        profile,
                        &path,
                        &offline_profile_id(spec, &path).unwrap_or_default(),
                        None,
                        "",
                        install,
                    ));
                }
            }
        }
        if candidates.is_empty() && matches!(spec.install, InstallStrategy::FileCopy(_)) {
            if let Some(setup) = spec.setup_candidate.and_then(|setup| setup()) {
                if let Some(setup) = self.reconcile_setup(setup) {
                    candidates.push(self.setup_row(setup));
                }
            }
        }
        candidates.sort_by(|left, right| {
            left.label
                .cmp(&right.label)
                .then(left.endpoint.fingerprint.cmp(&right.endpoint.fingerprint))
        });
        self.remember_discovery(&candidates, active);
        Ok(candidates)
    }

    async fn attach(&self, candidate: &AgentCandidate) -> Result<AttachedInstance, AdapterError> {
        let spec = self.config.spec;
        if self.runtime.is_none() {
            return Err(AdapterError::Unsupported);
        }
        let runtimes = self.runtime_dirs();
        let instance = connect_any(spec, &runtimes, &candidate.endpoint.descriptor).await?;
        if self.config.product_home.is_some()
            && canonical_profile_path(&instance.hello.home_dir)
                .ok()
                .as_ref()
                != Some(&self.home)
        {
            return Err(AdapterError::AttachmentRejected(format!(
                "{} App Server home is outside the configured scope",
                spec.display_name
            )));
        }
        let current = self.runtime_candidate(&instance);
        if current != *candidate || current.install != InstallState::Installed {
            return Err(AdapterError::AttachmentRejected(format!(
                "{} App Server identity, installation or capabilities changed",
                spec.display_name
            )));
        }
        let identity = InstanceIdentity {
            product_key: current.product,
            registration: current.registration_key,
            incarnation: instance.hello.incarnation_id.clone(),
            label: current.label,
            store: current.store,
        };
        let capabilities = instance.hello.operations(spec);
        let features = instance.hello.source_features();
        let profile = instance.hello.profile_dir.clone();
        let marker = self.restart_marker(self.fence_scope(&profile));
        let fenced = Arc::clone(&self.fenced_incarnations);
        let incarnation = identity.incarnation.clone();
        instance.rpc.fence_installation(move || {
            !previous_plugin_installed(spec, &profile)
                && !fenced
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .contains(&incarnation)
                && !marked_for_restart(marker.as_deref(), &incarnation)
        });
        instance.rpc.start_heartbeat(identity.incarnation.clone());
        Ok(AttachedInstance {
            connection: Arc::new(AppServerConnection::new(
                spec,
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

/// Whether a live single-file plugin matches the bundled version.
///
/// The plugin reports its own package version as `server_version` (whereas
/// `product_version` carries the host product release, e.g. OpenCode 1.19.6).
fn live_current(instance: &Instance, bundled: &str) -> bool {
    instance.hello.server_version == bundled
}

fn running_version(instance: &Instance) -> Option<String> {
    Some(instance.hello.server_version.clone())
}

fn update_detail(display_name: &str, bundled: &str) -> Option<String> {
    Some(format!(
        "Update the {display_name} App Server plugin to {bundled}."
    ))
}

fn restart_detail(display_name: &str) -> Option<String> {
    Some(format!(
        "Restart {display_name} to load the App Server plugin."
    ))
}

fn uninstall_restart_detail(display_name: &str) -> Option<String> {
    Some(format!(
        "Restart {display_name} to finish unloading the App Server plugin."
    ))
}

fn profile_unavailable(spec: &ProductSpec) -> String {
    format!("The {} profile is unavailable.", spec.display_name)
}

fn candidate(
    spec: &'static ProductSpec,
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
        product: spec.product.into(),
        agent_key: profile_id.into(),
        profile: profile.into(),
        locator: path.to_str().map(str::to_owned),
        display_hint: profile.into(),
        instance_id: incarnation.map(str::to_owned),
        registration_key: profile_id.into(),
        label: spec.candidate_label(profile),
        endpoint: EndpointRef {
            fingerprint: hex::encode(fingerprint.finalize()),
            descriptor: endpoint.into(),
        },
        store: StoreKind::Isolated,
        install,
        live: incarnation.is_some(),
    }
}
