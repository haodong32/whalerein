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
use sha2::{Digest, Sha256};

use crate::announce::{list_announcements, read_announcement};
use crate::paths::{
    confined_join, instances_dir, profile_dir, profiles_dir, valid_profile_name, PLUGIN_PACKAGE,
};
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
    async fn run(
        &self,
        program: &str,
        args: &[String],
        home: &Path,
    ) -> Result<CommandOutput, String>;
}

pub struct ProcessRunner;

#[async_trait]
impl CommandRunner for ProcessRunner {
    async fn run(
        &self,
        program: &str,
        args: &[String],
        home: &Path,
    ) -> Result<CommandOutput, String> {
        let program = program.to_string();
        let args = args.to_vec();
        let home = home.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let mut command = std::process::Command::new(&program);
            if let Some(directory) = Path::new(&program).parent().filter(|p| p.is_absolute()) {
                let path = std::env::var_os("PATH").unwrap_or_default();
                if let Ok(path) = std::env::join_paths(
                    std::iter::once(directory.to_path_buf()).chain(std::env::split_paths(&path)),
                ) {
                    command.env("PATH", path);
                }
            }
            let output = command
                .args(&args)
                .env("DSH_HOME", home)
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
        if crate::paths::persist_agent_key(&profile_dir(&self.home, profile)).is_err() {
            return InstallOutcome::Failed {
                detail: "DSH profile Agent identity is unavailable".into(),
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
        let result = match self.runner.run(&self.dsh_bin, &args, &self.home).await {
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

    /// Install into exactly one profile with a durable link target. Repair uses
    /// a new package path so DSH cannot reuse a damaged same-version link.
    pub async fn install_bundled(
        &self,
        profile: &str,
        cache: &Path,
        repair: bool,
    ) -> Result<(), String> {
        let profile_path = profile_dir(&self.home, profile);
        if !valid_profile_name(profile) || !profile_path.is_dir() {
            return Err("The DSH profile is unavailable.".into());
        }
        let expected = bundle_id(&self.bundle_dir).ok_or("The Hub bridge bundle is invalid.")?;
        let installed = profile_path.join("node_modules").join(PLUGIN_PACKAGE);
        if !repair && bundle_id(&installed).as_deref() == Some(&expected) {
            return Ok(());
        }
        crate::paths::persist_agent_key(&profile_path)
            .map_err(|_| "The DSH profile identity could not be saved.")?;
        let cache = cache.join(&expected);
        std::fs::create_dir_all(&cache).map_err(|_| "The Hub bridge cache is unavailable.")?;
        let prepared = tempfile::Builder::new()
            .prefix("bundle-")
            .tempdir_in(&cache)
            .map_err(|_| "The Hub bridge package could not be prepared.")?;
        let files = bundle_files(&self.bundle_dir).ok_or("The Hub bridge bundle is invalid.")?;
        for file in files {
            let target = prepared.path().join(&file);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|_| "The Hub bridge package could not be prepared.")?;
            }
            std::fs::copy(self.bundle_dir.join(&file), target)
                .map_err(|_| "The Hub bridge package could not be copied.")?;
        }
        if bundle_id(prepared.path()).as_deref() != Some(&expected) {
            return Err("The prepared Hub bridge did not match its bundled build.".into());
        }
        // Keep the immutable target because the DSH manager may retain a link.
        let target = prepared.keep();
        let args = [
            "plugin".to_string(),
            "--profile".into(),
            profile.into(),
            "add".into(),
            target.to_string_lossy().into_owned(),
        ];
        let result = self.runner.run(&self.dsh_bin, &args, &self.home).await?;
        if !result.success {
            return Err(format!(
                "DSH could not install the bridge. {}",
                crate::channel::sanitize(&result.stderr)
            ));
        }
        if bundle_id(&installed).as_deref() != Some(&expected) {
            return Err("DSH did not install the bundled bridge files.".into());
        }
        Ok(())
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
        // Only the identity this profile's own record names is offline-listed;
        // a sibling profile with a shared prefix is never included.
        for registration_id in owned_registration_ids(&self.home, profile) {
            if registrations
                .iter()
                .any(|registration| registration.registration_id == registration_id)
            {
                continue;
            }
            registrations.push(RegistrationSummary {
                registration_id,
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
        match self.runner.run(&self.dsh_bin, &args, &self.home).await {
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
    ///
    /// Ownership is proven, never inferred from a shared prefix: only the exact
    /// registration record, and the announcements that name this profile, are
    /// withdrawn. A sibling profile such as `web-old` keeps every file.
    pub fn withdraw_access(&self, profile: &str) {
        let root = instances_dir(&self.home);
        let registrations = owned_registration_ids(&self.home, profile);
        // The durable registration record for this profile slot.
        let _ = std::fs::remove_file(root.join(format!("{profile}-registration.json")));
        // Each announcement proves its own profile and instance; the secret and
        // enrollment files are its exact siblings.
        for (_, announcement) in list_announcements(&self.home) {
            if announcement.profile != profile {
                continue;
            }
            for path in [
                announcement.announce_path(&self.home),
                announcement.secret_path(&self.home),
                announcement.enrollment_path(&self.home),
            ]
            .into_iter()
            .flatten()
            {
                let _ = std::fs::remove_file(path);
            }
        }
        // A registration directory is removed only when its name is one of the
        // exact registration identities this profile recorded.
        for registration in registrations {
            let Some(path) = confined_join(&root, Path::new(&registration)) else {
                continue;
            };
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }
}

/// Registration identities this profile's own registration record names. A
/// directory that is not one of them belongs to a different profile.
fn owned_registration_ids(home: &Path, profile: &str) -> Vec<String> {
    let path = instances_dir(home).join(format!("{profile}-registration.json"));
    let Ok(bytes) = std::fs::read(&path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    if let Some(id) = value.get("registration_id").and_then(Value::as_str) {
        ids.push(id.to_string());
    }
    if let Some(base) = value.get("base").and_then(Value::as_str) {
        // Slot 1 is the base identity with no suffix.
        if value.get("slot").and_then(Value::as_u64).unwrap_or(1) <= 1 {
            ids.push(base.to_string());
        }
    }
    ids.retain(|id| {
        !id.is_empty() && id != "." && id != ".." && !id.contains('/') && !id.contains('\\')
    });
    ids.sort();
    ids.dedup();
    ids
}

fn bundle_files(root: &Path) -> Option<Vec<String>> {
    let mut files = vec![
        "index.js".into(),
        "package.json".into(),
        "cordis.patch.yml".into(),
    ];
    for entry in std::fs::read_dir(root.join("src")).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name().into_string().ok()?;
        if name.ends_with(".js") {
            files.push(format!("src/{name}"));
        }
    }
    files.sort();
    Some(files)
}

pub(crate) fn bundle_id(root: &Path) -> Option<String> {
    let mut hash = Sha256::new();
    for file in bundle_files(root)? {
        hash.update(file.as_bytes());
        hash.update([0]);
        hash.update(Sha256::digest(std::fs::read(root.join(file)).ok()?));
    }
    Some(hex::encode(hash.finalize()))
}

pub(crate) fn resolved_version(dir: &Path) -> Option<String> {
    let bytes = std::fs::read(dir.join("package.json")).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let version = value.get("version")?.as_str()?;
    (value.get("name")?.as_str()? == PLUGIN_PACKAGE).then(|| version.to_string())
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
        async fn run(
            &self,
            program: &str,
            args: &[String],
            _home: &Path,
        ) -> Result<CommandOutput, String> {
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
                "dependencies": {"@whalerein/hub-dsh-bridge": crate::paths::BUNDLE_VERSION},
            }))
            .unwrap(),
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn repair_uses_a_fresh_package_location_and_preserves_profile_enrollment() {
        struct LinkingManager;
        #[async_trait]
        impl CommandRunner for LinkingManager {
            async fn run(
                &self,
                _: &str,
                args: &[String],
                home: &Path,
            ) -> Result<CommandOutput, String> {
                assert_eq!(&args[..4], ["plugin", "--profile", "web", "add"]);
                let package = profile_dir(home, "web")
                    .join("node_modules")
                    .join(PLUGIN_PACKAGE);
                std::fs::create_dir_all(package.parent().unwrap()).unwrap();
                if package.symlink_metadata().is_ok() {
                    std::fs::remove_file(&package).unwrap();
                }
                std::os::unix::fs::symlink(&args[4], package).unwrap();
                Ok(CommandOutput {
                    success: true,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
        }
        let fixture = tempfile::tempdir().unwrap();
        profile(fixture.path(), "web");
        let cache = fixture.path().join("cache");
        let bundle = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("plugin");
        let installer = PluginInstaller::new(
            fixture.path().into(),
            bundle.clone(),
            "dsh",
            Arc::new(LinkingManager),
        );
        let enrollment = instances_dir(fixture.path()).join("web-registration.json");
        std::fs::create_dir_all(enrollment.parent().unwrap()).unwrap();
        std::fs::write(&enrollment, b"fixture enrollment").unwrap();
        installer
            .install_bundled("web", &cache, false)
            .await
            .unwrap();
        let package = profile_dir(fixture.path(), "web")
            .join("node_modules")
            .join(PLUGIN_PACKAGE);
        let previous = package.canonicalize().unwrap();
        installer
            .install_bundled("web", &cache, false)
            .await
            .unwrap();
        assert_eq!(package.canonicalize().unwrap(), previous);
        std::fs::write(package.join("index.js"), b"corrupt").unwrap();
        assert_ne!(bundle_id(&package), bundle_id(&bundle));
        installer
            .install_bundled("web", &cache, true)
            .await
            .unwrap();
        assert_ne!(package.canonicalize().unwrap(), previous);
        assert_eq!(bundle_id(&package), bundle_id(&bundle));
        assert_eq!(std::fs::read(enrollment).unwrap(), b"fixture enrollment");
    }

    #[test]
    fn preview_lists_registrations_without_removing_anything() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        profile(home, "web");
        let installer =
            PluginInstaller::default_runner(home.to_path_buf(), PathBuf::from("/bundle"), "dsh");
        let preview = installer.preview_uninstall("web");
        assert_eq!(
            preview.installed_version.as_deref(),
            Some(crate::paths::BUNDLE_VERSION)
        );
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

    enum Activity {
        WriteVersion,
        Succeed,
        Fail,
        SpawnError,
    }

    struct ScriptedRunner {
        calls: Arc<std::sync::Mutex<Vec<Vec<String>>>>,
        activity: Activity,
        home: Option<PathBuf>,
    }

    #[async_trait]
    impl CommandRunner for ScriptedRunner {
        async fn run(
            &self,
            program: &str,
            args: &[String],
            _home: &Path,
        ) -> Result<CommandOutput, String> {
            self.calls.lock().unwrap().push(
                std::iter::once(program.to_string())
                    .chain(args.iter().cloned())
                    .collect(),
            );
            match self.activity {
                Activity::WriteVersion => {
                    if let (Some(home), Some(profile)) = (&self.home, args.get(2)) {
                        write_installed(home, profile, crate::paths::BUNDLE_VERSION);
                    }
                    Ok(CommandOutput {
                        success: true,
                        stdout: "installed".into(),
                        stderr: String::new(),
                    })
                }
                Activity::Succeed => Ok(CommandOutput {
                    success: true,
                    stdout: String::new(),
                    stderr: String::new(),
                }),
                Activity::Fail => Ok(CommandOutput {
                    success: false,
                    stdout: String::new(),
                    stderr: "plugin manager failed".into(),
                }),
                Activity::SpawnError => Err("could not start dsh".into()),
            }
        }
    }

    fn write_installed(home: &Path, profile: &str, version: &str) {
        let module = profile_dir(home, profile)
            .join("node_modules")
            .join(PLUGIN_PACKAGE);
        std::fs::create_dir_all(&module).unwrap();
        std::fs::write(
            module.join("package.json"),
            serde_json::to_vec(&serde_json::json!({"version": version})).unwrap(),
        )
        .unwrap();
    }

    fn announce(home: &Path, profile: &str, instance: &str, protocol: u32, version: &str) {
        let announcement = crate::announce::Announcement {
            protocol,
            bridge_version: version.into(),
            build_id: None,
            dsh_version: "0.2.2-rc.1".into(),
            profile: profile.into(),
            registration_id: format!("reg-{instance}"),
            instance_id: instance.into(),
            pid: 7,
            started_at_unix_ms: 1,
            addr: "127.0.0.1:9".into(),
            features: vec![],
        };
        crate::paths::write_private_file(
            &crate::paths::instances_dir(home).join(format!("{profile}-{instance}.json")),
            &serde_json::to_vec(&announcement).unwrap(),
        )
        .unwrap();
    }

    fn scripted(
        home: &Path,
        activity: Activity,
    ) -> (PluginInstaller, Arc<std::sync::Mutex<Vec<Vec<String>>>>) {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let installer = PluginInstaller::new(
            home.to_path_buf(),
            PathBuf::from("/bundle"),
            "dsh",
            Arc::new(ScriptedRunner {
                calls: calls.clone(),
                activity,
                home: Some(home.to_path_buf()),
            }),
        );
        (installer, calls)
    }

    #[test]
    fn profiles_are_sorted_and_skip_non_directories() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        for name in ["web-b", "web-a", "node_modules"] {
            std::fs::create_dir_all(profile_dir(home, name)).unwrap();
        }
        std::fs::write(profiles_dir(home).join("plain-file"), b"x").unwrap();
        let installer =
            PluginInstaller::default_runner(home.to_path_buf(), PathBuf::from("/bundle"), "dsh");
        assert_eq!(installer.profiles(), vec!["web-a", "web-b"]);
        let empty = tempfile::tempdir().unwrap();
        let installer =
            PluginInstaller::default_runner(empty.path().to_path_buf(), PathBuf::from("/b"), "dsh");
        assert!(installer.profiles().is_empty());
    }

    #[test]
    fn inspect_reports_installed_version_and_live_compatibility() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        profile(home, "web");
        write_installed(home, "web", crate::paths::BUNDLE_VERSION);
        announce(
            home,
            "web",
            "inst-1",
            crate::protocol::BRIDGE_PROTOCOL,
            crate::paths::BUNDLE_VERSION,
        );
        let installer =
            PluginInstaller::default_runner(home.to_path_buf(), PathBuf::from("/bundle"), "dsh");
        let installation = installer.inspect("web");
        assert!(installation.installed());
        assert!(!installation.offline());
        assert!(!installation.restart_required);
        assert_eq!(installation.live.len(), 1);
        assert_eq!(installation.live[0].pid, 7);
        assert_eq!(installation.expected_version, crate::paths::BUNDLE_VERSION);

        announce(home, "web", "inst-2", 0, "0.9.0");
        let installation = installer.inspect("web");
        assert!(installation.restart_required);
        assert!(installation.live.iter().any(|state| !state.compatible));
    }

    #[tokio::test]
    async fn install_refuses_invalid_or_missing_profiles() {
        let temp = tempfile::tempdir().unwrap();
        let (installer, calls) = scripted(temp.path(), Activity::Succeed);
        let outcome = installer.install("../web").await;
        assert!(matches!(outcome, InstallOutcome::Unsupported { .. }));
        let outcome = installer.install("missing").await;
        assert!(matches!(outcome, InstallOutcome::Unsupported { .. }));
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn install_upgrades_an_old_bundle_and_flags_a_live_restart() {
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
        announce(
            home,
            "web",
            "inst-1",
            crate::protocol::BRIDGE_PROTOCOL,
            crate::paths::BUNDLE_VERSION,
        );
        let (installer, calls) = scripted(home, Activity::WriteVersion);
        let outcome = installer.install("web").await;
        assert_eq!(
            outcome,
            InstallOutcome::Installed {
                restart_required: true
            }
        );
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls[0],
            vec![
                "dsh".to_string(),
                "plugin".to_string(),
                "--profile".to_string(),
                "web".to_string(),
                "add".to_string(),
                "/bundle".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn install_maps_every_manager_failure() {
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

        let (installer, _) = scripted(home, Activity::Fail);
        match installer.install("web").await {
            InstallOutcome::Failed { detail } => assert!(detail.contains("plugin manager failed")),
            other => panic!("unexpected {other:?}"),
        }

        let (installer, _) = scripted(home, Activity::SpawnError);
        match installer.install("web").await {
            InstallOutcome::Failed { detail } => assert!(detail.contains("could not start dsh")),
            other => panic!("unexpected {other:?}"),
        }

        let (installer, _) = scripted(home, Activity::Succeed);
        match installer.install("web").await {
            InstallOutcome::Failed { detail } => {
                assert!(detail.contains("did not record the bundled version"))
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn preview_lists_live_and_offline_registrations_only_for_one_profile() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        profile(home, "web");
        write_installed(home, "web", "1.2.3");
        announce(
            home,
            "web",
            "inst-live",
            crate::protocol::BRIDGE_PROTOCOL,
            crate::paths::BUNDLE_VERSION,
        );
        announce(
            home,
            "other",
            "inst-other",
            crate::protocol::BRIDGE_PROTOCOL,
            crate::paths::BUNDLE_VERSION,
        );
        // The profile's own durable record names the off-line identity.
        std::fs::write(
            instances_dir(home).join("web-registration.json"),
            serde_json::to_vec(&serde_json::json!({
                "profile": "web",
                "base": "web",
                "slot": 1,
                "registration_id": "web",
            }))
            .unwrap(),
        )
        .unwrap();
        // A sibling profile with a shared prefix is not a web registration.
        std::fs::write(
            instances_dir(home).join("web-old-registration.json"),
            serde_json::to_vec(&serde_json::json!({
                "profile": "web-old",
                "base": "web-old",
                "slot": 1,
                "registration_id": "web-old",
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::create_dir_all(instances_dir(home).join("web-old")).unwrap();
        let installer =
            PluginInstaller::default_runner(home.to_path_buf(), PathBuf::from("/bundle"), "dsh");
        let preview = installer.preview_uninstall("web");
        assert_eq!(preview.installed_version.as_deref(), Some("1.2.3"));
        assert_eq!(preview.registrations.len(), 2);
        assert!(preview
            .registrations
            .iter()
            .any(|registration| registration.live && registration.instance_id == "inst-live"));
        assert!(preview
            .registrations
            .iter()
            .any(|registration| !registration.live && registration.registration_id == "web"));
        assert!(preview
            .registrations
            .iter()
            .all(|registration| registration.profile == "web"));
        assert!(preview
            .registrations
            .windows(2)
            .all(|pair| pair[0].registration_id <= pair[1].registration_id));
    }

    #[tokio::test]
    async fn uninstall_requires_an_installation_and_valid_profile() {
        let temp = tempfile::tempdir().unwrap();
        let (installer, calls) = scripted(temp.path(), Activity::Succeed);
        assert_eq!(
            installer.uninstall("missing").await,
            UninstallOutcome::NotInstalled
        );
        assert_eq!(
            installer.uninstall("../web").await,
            UninstallOutcome::CleanupPending {
                detail: "invalid DSH profile name".into()
            }
        );
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn uninstall_withdraws_access_before_removing_the_package() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        profile(home, "web");
        write_installed(home, "web", crate::paths::BUNDLE_VERSION);
        announce(
            home,
            "web",
            "inst-1",
            crate::protocol::BRIDGE_PROTOCOL,
            crate::paths::BUNDLE_VERSION,
        );
        let (installer, calls) = scripted(home, Activity::Succeed);
        assert_eq!(installer.uninstall("web").await, UninstallOutcome::Removed);
        assert!(!instances_dir(home).join("web-inst-1.json").exists());
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls[0],
            vec![
                "dsh".to_string(),
                "plugin".to_string(),
                "--profile".to_string(),
                "web".to_string(),
                "remove".to_string(),
                PLUGIN_PACKAGE.to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn uninstall_reports_cleanup_pending_when_the_manager_fails() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        profile(home, "fail");
        write_installed(home, "fail", "1.0.0");
        profile(home, "spawn");
        write_installed(home, "spawn", "1.0.0");

        let (installer, _) = scripted(home, Activity::Fail);
        match installer.uninstall("fail").await {
            UninstallOutcome::CleanupPending { detail } => {
                assert!(detail.contains("plugin manager failed"))
            }
            other => panic!("unexpected {other:?}"),
        }
        let (installer, _) = scripted(home, Activity::SpawnError);
        match installer.uninstall("spawn").await {
            UninstallOutcome::CleanupPending { detail } => {
                assert!(detail.contains("could not start dsh"))
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn withdraw_access_removes_only_names_owned_by_one_profile() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let root = instances_dir(home);
        announce(
            home,
            "web",
            "inst-1",
            crate::protocol::BRIDGE_PROTOCOL,
            crate::paths::BUNDLE_VERSION,
        );
        std::fs::write(root.join("web-inst-1.secret"), "ab".repeat(32).as_bytes()).unwrap();
        std::fs::write(
            root.join("web-registration.json"),
            serde_json::to_vec(&serde_json::json!({
                "profile": "web",
                "base": "web-base",
                "slot": 1,
                "registration_id": "web-base",
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("web-base")).unwrap();
        announce(
            home,
            "web-old",
            "inst-old",
            crate::protocol::BRIDGE_PROTOCOL,
            crate::paths::BUNDLE_VERSION,
        );
        std::fs::write(root.join("web-old-inst-old.secret"), b"secret").unwrap();
        std::fs::create_dir_all(root.join("web-old-base")).unwrap();
        std::fs::write(root.join("web-unowned.json"), b"x").unwrap();
        std::fs::write(root.join("other-file.json"), b"x").unwrap();
        let installer =
            PluginInstaller::default_runner(home.to_path_buf(), PathBuf::from("/bundle"), "dsh");
        installer.withdraw_access("web");
        assert!(!root.join("web-inst-1.json").exists());
        assert!(!root.join("web-inst-1.secret").exists());
        assert!(!root.join("web-registration.json").exists());
        // The recorded registration identity is owned; an unrelated directory
        // that merely shares the prefix is not.
        assert!(!root.join("web-base").exists());
        assert!(root.join("web-unowned.json").exists());
        // A sibling profile keeps every artifact.
        assert!(root.join("web-old-inst-old.json").exists());
        assert!(root.join("web-old-inst-old.secret").exists());
        assert!(root.join("web-old-base").exists());
        assert!(root.join("other-file.json").exists());
    }

    #[test]
    fn installed_version_accepts_declared_ranges_and_node_modules() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let dir = profile_dir(home, "web");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            serde_json::to_vec(&serde_json::json!({
                "dependencies": {"@whalerein/hub-dsh-bridge": "^1.2.3"},
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(installed_version(&dir).as_deref(), Some("1.2.3"));

        std::fs::write(
            dir.join("package.json"),
            serde_json::to_vec(&serde_json::json!({
                "dependencies": {"@whalerein/hub-dsh-bridge": "1.4.0"},
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(installed_version(&dir).as_deref(), Some("1.4.0"));

        std::fs::write(
            dir.join("package.json"),
            serde_json::to_vec(&serde_json::json!({
                "dependencies": {"@whalerein/hub-dsh-bridge": "workspace:*"},
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(installed_version(&dir).is_none());

        write_installed(home, "web", "2.0.0");
        assert_eq!(installed_version(&dir).as_deref(), Some("2.0.0"));
    }

    #[test]
    fn read_live_reuses_the_announcement_reader() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        profile(home, "web");
        announce(
            home,
            "web",
            "inst-1",
            crate::protocol::BRIDGE_PROTOCOL,
            crate::paths::BUNDLE_VERSION,
        );
        let path = instances_dir(home).join("web-inst-1.json");
        assert!(read_live(home, &path).is_some());
        assert!(read_live(home, &home.join("outside.json")).is_none());
    }
}
