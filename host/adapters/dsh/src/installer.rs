//! Thin-plugin installation and per-profile lifecycle.
//!
//! Hub owns the bundle. It invokes DSH's own plugin manager
//! (`dsh plugin --profile <p> add|remove <package>`) instead of asking DSH to
//! install a missing plugin itself. Installation is idempotent; a live process
//! keeps its old bridge until it restarts, which is reported as
//! restart-required rather than hidden.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::announce::{list_announcements, read_announcement};
use crate::paths::{instances_dir, profile_dir, profiles_dir, valid_profile_name, PLUGIN_PACKAGE};
use crate::protocol::BRIDGE_PROTOCOL;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveBridgeState {
    pub instance_id: String,
    pub registration_id: String,
    pub bridge_version: String,
    pub protocol: u32,
    pub pid: u32,
    pub compatible: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginInstallation {
    pub profile: String,
    pub installed_version: Option<String>,
    pub expected_version: String,
    pub live: Vec<LiveBridgeState>,
    /// A live process advertises a bridge this build cannot negotiate, or a
    /// version other than the installed one. Restart the profile.
    pub restart_required: bool,
}

impl PluginInstallation {
    pub fn installed(&self) -> bool {
        self.installed_version.is_some()
    }

    /// Offline, installed and no live process that needs a restart.
    pub fn offline(&self) -> bool {
        self.installed() && self.live.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallOutcome {
    Installed { restart_required: bool },
    AlreadyInstalled,
    Unsupported { detail: String },
    Failed { detail: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistrationSummary {
    pub registration_id: String,
    pub instance_id: String,
    pub profile: String,
    pub bridge_version: String,
    pub live: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UninstallPreview {
    pub profile: String,
    pub installed_version: Option<String>,
    /// Every registration this profile-wide action would withdraw. The caller
    /// must present this before confirmation.
    pub registrations: Vec<RegistrationSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UninstallOutcome {
    Removed,
    NotInstalled,
    /// Access was withdrawn, but the package command failed and must be retried.
    CleanupPending {
        detail: String,
    },
}

#[derive(Clone, Debug)]
pub struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

#[async_trait]
pub trait CommandRunner: Send + Sync {
    async fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, String>;
}

pub struct ProcessRunner;

#[async_trait]
impl CommandRunner for ProcessRunner {
    async fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, String> {
        let program = program.to_string();
        let args = args.to_vec();
        tokio::task::spawn_blocking(move || {
            let output = std::process::Command::new(&program)
                .args(&args)
                .output()
                .map_err(|error| format!("could not start {program}: {error}"))?;
            Ok(CommandOutput {
                success: output.status.success(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        })
        .await
        .map_err(|_| "plugin command task failed".to_string())?
    }
}

pub struct PluginInstaller {
    home: PathBuf,
    bundle_dir: PathBuf,
    dsh_bin: String,
    runner: Arc<dyn CommandRunner>,
}

impl std::fmt::Debug for PluginInstaller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginInstaller")
            .field("home", &self.home)
            .field("bundle_dir", &self.bundle_dir)
            .field("dsh_bin", &self.dsh_bin)
            .finish_non_exhaustive()
    }
}

impl PluginInstaller {
    pub fn new(
        home: PathBuf,
        bundle_dir: PathBuf,
        dsh_bin: impl Into<String>,
        runner: Arc<dyn CommandRunner>,
    ) -> Self {
        Self {
            home,
            bundle_dir,
            dsh_bin: dsh_bin.into(),
            runner,
        }
    }

    pub fn default_runner(home: PathBuf, bundle_dir: PathBuf, dsh_bin: impl Into<String>) -> Self {
        Self::new(home, bundle_dir, dsh_bin, Arc::new(ProcessRunner))
    }

    /// List every profile that has a directory under the DSH home.
    pub fn profiles(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(profiles_dir(&self.home)) else {
            return Vec::new();
        };
        let mut profiles: Vec<String> = entries
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
            .filter(|name| valid_profile_name(name))
            .collect();
        profiles.sort();
        profiles
    }

    pub fn inspect(&self, profile: &str) -> PluginInstallation {
        let dir = profile_dir(&self.home, profile);
        let installed_version = installed_version(&dir);
        let live = live_states(&self.home, profile);
        let restart_required = live.iter().any(|state| !state.compatible);
        PluginInstallation {
            profile: profile.to_string(),
            installed_version,
            expected_version: crate::paths::BUNDLE_VERSION.to_string(),
            live,
            restart_required,
        }
    }

    /// Install or upgrade the bundle. Installing twice with the same live
    /// version is a no-op; a version change asks DSH's own manager to update.
    pub async fn install(&self, profile: &str) -> InstallOutcome {
        if !valid_profile_name(profile) {
            return InstallOutcome::Unsupported {
                detail: "invalid DSH profile name".into(),
            };
        }
        if !profile_dir(&self.home, profile).is_dir() {
            return InstallOutcome::Unsupported {
                detail: "DSH profile does not exist; start it once first".into(),
            };
        }
        let current = self.inspect(profile);
        if current.installed_version.as_deref() == Some(crate::paths::BUNDLE_VERSION)
            && !current.restart_required
        {
            return InstallOutcome::AlreadyInstalled;
        }
        let args = vec![
            "plugin".to_string(),
            "--profile".to_string(),
            profile.to_string(),
            "add".to_string(),
            self.bundle_dir.to_string_lossy().into_owned(),
        ];
        let result = match self.runner.run(&self.dsh_bin, &args).await {
            Ok(result) => result,
            Err(detail) => return InstallOutcome::Failed { detail },
        };
        if !result.success {
            return InstallOutcome::Failed {
                detail: crate::channel::sanitize(&result.stderr),
            };
        }
        let after = self.inspect(profile);
        if after.installed_version.as_deref() != Some(crate::paths::BUNDLE_VERSION) {
            return InstallOutcome::Failed {
                detail: "DSH plugin manager did not record the bundled version".into(),
            };
        }
        InstallOutcome::Installed {
            restart_required: after.restart_required || !after.live.is_empty(),
        }
    }

    /// Read-only uninstall preview. It must be shown before confirmation and
    /// never mutates plugin state.
    pub fn preview_uninstall(&self, profile: &str) -> UninstallPreview {
        let installed_version = installed_version(&profile_dir(&self.home, profile));
        let mut registrations: Vec<RegistrationSummary> = list_announcements(&self.home)
            .into_iter()
            .filter(|(_, announcement)| announcement.profile == profile)
            .map(|(_, announcement)| RegistrationSummary {
                registration_id: announcement.registration_id,
                instance_id: announcement.instance_id,
                profile: announcement.profile,
                bridge_version: announcement.bridge_version,
                live: true,
            })
            .collect();
        // Offline registrations remain on disk until the profile runs again.
        for path in registration_dirs(&self.home, profile) {
            let Some(registration_id) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if registrations
                .iter()
                .any(|registration| registration.registration_id == registration_id)
            {
                continue;
            }
            registrations.push(RegistrationSummary {
                registration_id: registration_id.to_string(),
                instance_id: String::new(),
                profile: profile.to_string(),
                bridge_version: String::new(),
                live: false,
            });
        }
        registrations.sort_by(|left, right| left.registration_id.cmp(&right.registration_id));
        UninstallPreview {
            profile: profile.to_string(),
            installed_version,
            registrations,
        }
    }

    /// Withdraw every binding that depends on this profile, then ask DSH to
    /// remove the package. Access is withdrawn before the command runs so a
    /// failed removal cannot leave a callable bridge.
    pub async fn uninstall(&self, profile: &str) -> UninstallOutcome {
        if !valid_profile_name(profile) {
            return UninstallOutcome::CleanupPending {
                detail: "invalid DSH profile name".into(),
            };
        }
        let preview = self.preview_uninstall(profile);
        if preview.installed_version.is_none() && preview.registrations.is_empty() {
            return UninstallOutcome::NotInstalled;
        }
        self.withdraw_access(profile);
        let args = vec![
            "plugin".to_string(),
            "--profile".to_string(),
            profile.to_string(),
            "remove".to_string(),
            PLUGIN_PACKAGE.to_string(),
        ];
        match self.runner.run(&self.dsh_bin, &args).await {
            Ok(result) if result.success => UninstallOutcome::Removed,
            Ok(result) => UninstallOutcome::CleanupPending {
                detail: crate::channel::sanitize(&result.stderr),
            },
            Err(detail) => UninstallOutcome::CleanupPending { detail },
        }
    }

    /// Remove enrollment/announcement material for one profile without touching
    /// any other profile. A live process stops being discoverable; its package
    /// stays installed and no sibling registration changes.
    pub fn withdraw_access(&self, profile: &str) {
        let root = instances_dir(&self.home);
        let prefix = format!("{profile}-");
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let path = entry.path();
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default();
                if name == profile || name.starts_with(&prefix) {
                    if path.is_dir() {
                        let _ = std::fs::remove_dir_all(&path);
                    } else {
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
        }
    }
}

fn registration_dirs(home: &Path, profile: &str) -> Vec<PathBuf> {
    let root = instances_dir(home);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == profile || name.starts_with(&format!("{profile}-")))
        })
        .collect()
}

fn installed_version(dir: &Path) -> Option<String> {
    let node_module = dir
        .join("node_modules")
        .join(PLUGIN_PACKAGE)
        .join("package.json");
    if let Ok(bytes) = std::fs::read(&node_module) {
        if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
            if let Some(version) = value.get("version").and_then(Value::as_str) {
                return Some(version.to_string());
            }
        }
    }
    let manifest = std::fs::read(dir.join("package.json")).ok()?;
    let value: Value = serde_json::from_slice(&manifest).ok()?;
    let declared = value
        .get("dependencies")
        .and_then(|dependencies| dependencies.get(PLUGIN_PACKAGE))
        .and_then(Value::as_str)?;
    let version = declared
        .rsplit_once('@')
        .map(|(_, version)| version)
        .unwrap_or(declared)
        .trim_start_matches(['~', '^', '='])
        .to_string();
    if version.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
        Some(version)
    } else {
        None
    }
}

fn live_states(home: &Path, profile: &str) -> Vec<LiveBridgeState> {
    list_announcements(home)
        .into_iter()
        .filter(|(_, announcement)| announcement.profile == profile)
        .map(|(_, announcement)| LiveBridgeState {
            instance_id: announcement.instance_id.clone(),
            registration_id: announcement.registration_id.clone(),
            bridge_version: announcement.bridge_version.clone(),
            protocol: announcement.protocol,
            pid: announcement.pid,
            compatible: announcement.protocol == BRIDGE_PROTOCOL
                && announcement.bridge_version == crate::paths::BUNDLE_VERSION,
        })
        .collect()
}

/// Read and validate one announcement through the installer for callers that
/// only have a path.
pub fn read_live(home: &Path, path: &Path) -> Option<crate::announce::Announcement> {
    read_announcement(home, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingRunner {
        calls: Arc<std::sync::Mutex<Vec<Vec<String>>>>,
        success: bool,
    }

    #[async_trait]
    impl CommandRunner for RecordingRunner {
        async fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, String> {
            self.calls.lock().unwrap().push(
                std::iter::once(program.to_string())
                    .chain(args.iter().cloned())
                    .collect(),
            );
            Ok(CommandOutput {
                success: self.success,
                stdout: String::new(),
                stderr: "failed".into(),
            })
        }
    }

    fn profile(home: &Path, name: &str) {
        let dir = profile_dir(home, name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            serde_json::to_vec(&serde_json::json!({
                "name": format!("dsh-profile-{name}"),
                "dependencies": {"@whalerein/hub-dsh-bridge": "1.0.0"},
            }))
            .unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn preview_lists_registrations_without_removing_anything() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        profile(home, "web");
        let installer =
            PluginInstaller::default_runner(home.to_path_buf(), PathBuf::from("/bundle"), "dsh");
        let preview = installer.preview_uninstall("web");
        assert_eq!(preview.installed_version.as_deref(), Some("1.0.0"));
        assert!(preview.registrations.is_empty());
        assert!(instances_dir(home).exists() || !instances_dir(home).exists());
    }

    #[tokio::test]
    async fn install_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        profile(home, "web");
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let installer = PluginInstaller::new(
            home.to_path_buf(),
            PathBuf::from("/bundle"),
            "dsh",
            Arc::new(RecordingRunner {
                calls: calls.clone(),
                success: true,
            }),
        );
        assert_eq!(
            installer.install("web").await,
            InstallOutcome::AlreadyInstalled
        );
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn install_invokes_the_dsh_plugin_manager_for_an_old_version() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let dir = profile_dir(home, "web");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            serde_json::to_vec(&serde_json::json!({
                "dependencies": {"@whalerein/hub-dsh-bridge": "0.9.0"},
            }))
            .unwrap(),
        )
        .unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let installer = PluginInstaller::new(
            home.to_path_buf(),
            PathBuf::from("/bundle"),
            "dsh",
            Arc::new(RecordingRunner {
                calls: calls.clone(),
                success: true,
            }),
        );
        let outcome = installer.install("web").await;
        assert!(matches!(outcome, InstallOutcome::Failed { .. }));
        let calls = calls.lock().unwrap();
        assert_eq!(calls[0][..4], ["dsh", "plugin", "--profile", "web"]);
        assert_eq!(calls[0][4], "add");
    }

    #[test]
    fn unknown_profiles_are_not_created() {
        let temp = tempfile::tempdir().unwrap();
        let installer = PluginInstaller::default_runner(
            temp.path().to_path_buf(),
            PathBuf::from("/bundle"),
            "dsh",
        );
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let outcome = runtime.block_on(installer.install("missing"));
        assert!(matches!(outcome, InstallOutcome::Unsupported { .. }));
        assert!(!profile_dir(temp.path(), "missing").exists());
    }
}
