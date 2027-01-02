//! App Server installation through App Server's profile plugin manager.
//!
//! The command shape, bundle layout, manifest keys, legacy packages and error
//! redaction are supplied by [`ProductSpec`]; this module owns the generic
//! staging/command/verification state machine.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::AsyncReadExt as _;

use crate::paths::{profile_dir, valid_profile_name};
use crate::spec::{FileInstallSpec, InstallStrategy, ProductSpec};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallOutcome {
    Installed { restart_required: bool },
    AlreadyInstalled,
    Unsupported { detail: String },
    Failed { detail: String },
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

/// Build the managed child command for one plugin-manager invocation.
///
/// The child gets its own process group on Unix so a timeout or a cancelled
/// caller can terminate the whole tree (package-manager wrappers commonly
/// spawn grandchildren that inherit the captured pipes). `kill_on_drop` is the
/// final safety net for the direct child if the waiting future is dropped.
fn plugin_command(
    program: &str,
    args: &[String],
    home: &Path,
    spec: &'static ProductSpec,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    if let Some(directory) = Path::new(program).parent().filter(|p| p.is_absolute()) {
        let path = std::env::var_os("PATH").unwrap_or_default();
        if let Ok(path) = std::env::join_paths(
            std::iter::once(directory.to_path_buf()).chain(std::env::split_paths(&path)),
        ) {
            command.env("PATH", path);
        }
    }
    command
        .args(args)
        .env(spec.executable_env, home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    command
}

/// Kills the whole process group rooted at `pid` (the child spawned with
/// `process_group(0)` has its own pid as the group id).
#[cfg(unix)]
fn kill_plugin_process_group(pid: u32) {
    let Some(pgid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return;
    };
    let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
}

/// Owns the child's process group for the duration of the command. Dropping
/// the waiting future (cancellation) kills the group; a normal completion
/// disarms the guard so surviving background output is not touched.
struct ProcessGroupGuard {
    #[cfg(unix)]
    pgid: Option<u32>,
}

impl ProcessGroupGuard {
    fn new(child: &tokio::process::Child) -> Self {
        #[cfg(unix)]
        {
            Self { pgid: child.id() }
        }
        #[cfg(not(unix))]
        {
            let _ = child;
            Self {}
        }
    }

    fn disarm(&mut self) {
        #[cfg(unix)]
        {
            self.pgid = None;
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            kill_plugin_process_group(pgid);
        }
    }
}

/// Runs App Server CLI as a bounded child process with App Server home
/// exported.
///
/// A plugin-manager command that exceeds its deadline is killed together with
/// its descendants and reported as a failure, so a wedged package manager can
/// never leave the Settings action or the installation lock stuck forever.
pub struct ProcessRunner {
    spec: &'static ProductSpec,
    timeout: Duration,
}

impl ProcessRunner {
    pub fn new(spec: &'static ProductSpec, timeout: Duration) -> Self {
        Self { spec, timeout }
    }
}

#[async_trait]
impl CommandRunner for ProcessRunner {
    async fn run(
        &self,
        program: &str,
        args: &[String],
        home: &Path,
    ) -> Result<CommandOutput, String> {
        let spec = self.spec;
        let display = spec.display_name;
        let timeout = self.timeout;
        let mut child = match plugin_command(program, args, home, spec).spawn() {
            Ok(child) => child,
            Err(error) => {
                #[cfg(windows)]
                {
                    if program == spec.executable && error.kind() == std::io::ErrorKind::NotFound {
                        plugin_command(&format!("{}.cmd", spec.executable), args, home, spec)
                            .spawn()
                            .map_err(|_| {
                                format!("{display} could not be started for plugin setup")
                            })?
                    } else {
                        return Err(format!("{display} could not be started for plugin setup"));
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = error;
                    return Err(format!("{display} could not be started for plugin setup"));
                }
            }
        };
        let mut group = ProcessGroupGuard::new(&child);
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        // Read both pipes concurrently with waiting so a chatty command cannot
        // block on a full pipe, and a descendant holding a pipe open keeps the
        // command inside its deadline instead of hanging the installer.
        let wait_and_read = async {
            let wait = child.wait();
            let read_stdout = async {
                if let Some(mut pipe) = stdout_pipe.take() {
                    let _ = pipe.read_to_end(&mut stdout).await;
                }
            };
            let read_stderr = async {
                if let Some(mut pipe) = stderr_pipe.take() {
                    let _ = pipe.read_to_end(&mut stderr).await;
                }
            };
            let (status, _, _) = tokio::join!(wait, read_stdout, read_stderr);
            status
        };
        match tokio::time::timeout(timeout, wait_and_read).await {
            Ok(Ok(status)) => {
                group.disarm();
                Ok(CommandOutput {
                    success: status.success(),
                    stdout: String::from_utf8_lossy(&stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&stderr).into_owned(),
                })
            }
            Ok(Err(_)) => {
                // Waiting failed unexpectedly; make sure no descendant
                // outlives the failed command.
                drop(group);
                Err(format!("{display} could not be started for plugin setup"))
            }
            Err(_) => {
                // Deadline reached (or a descendant kept the pipes open):
                // terminate the whole group, reap the direct child, and report
                // a bounded failure. Dropping `group` sends SIGKILL to the
                // process group; `child.wait()` reaps the direct child.
                drop(group);
                // Unix: the group kill above already signalled the direct
                // child. Elsewhere (and as a belt-and-braces measure) ask the
                // child handle itself to terminate, then reap it.
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                Err(format!(
                    "{display} plugin setup timed out after {} seconds and was stopped.",
                    timeout.as_secs_f32()
                ))
            }
        }
    }
}

struct PreparedBundle {
    path: PathBuf,
    temp: Option<tempfile::TempDir>,
}

impl PreparedBundle {
    fn path(&self) -> &Path {
        &self.path
    }

    fn keep(mut self) {
        if let Some(temp) = self.temp.take() {
            let _ = temp.keep();
        }
    }
}

pub struct PluginInstaller {
    spec: &'static ProductSpec,
    home: PathBuf,
    bundle_dir: PathBuf,
    cache: Option<PathBuf>,
    executable: String,
    runner: Arc<dyn CommandRunner>,
}

#[derive(Clone, Debug)]
pub(crate) struct InstalledAppServer {
    pub version: Option<String>,
    pub compatible: bool,
}

/// Installed single-file plugin state derived from the version marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledFilePlugin {
    /// Version parsed from the first-line marker, if it is well formed.
    pub version: Option<String>,
}

impl PluginInstaller {
    pub(crate) fn new(
        spec: &'static ProductSpec,
        home: PathBuf,
        bundle_dir: PathBuf,
        cache: Option<PathBuf>,
        executable: String,
        runner: Arc<dyn CommandRunner>,
    ) -> Self {
        Self {
            spec,
            home,
            bundle_dir,
            cache,
            executable,
            runner,
        }
    }

    pub async fn install(&self, profile: &str, repair: bool) -> InstallOutcome {
        match self.spec.install {
            InstallStrategy::PackageManager => self.install_package_manager(profile, repair).await,
            InstallStrategy::FileCopy(file) => self.install_file(file, repair),
        }
    }

    async fn install_package_manager(&self, profile: &str, repair: bool) -> InstallOutcome {
        if !valid_profile_name(self.spec, profile)
            || !profile_dir(self.spec, &self.home, profile).is_dir()
        {
            return InstallOutcome::Unsupported {
                detail: format!(
                    "The {} profile does not exist. Open it once first.",
                    self.spec.display_name
                ),
            };
        }
        match self.install_inner(profile, repair).await {
            Ok(true) => InstallOutcome::Installed {
                restart_required: true,
            },
            Ok(false) => InstallOutcome::AlreadyInstalled,
            Err(detail) => InstallOutcome::Failed { detail },
        }
    }

    fn install_file(&self, file: &FileInstallSpec, repair: bool) -> InstallOutcome {
        let display = self.spec.display_name;
        if !(self.spec.platform_supported)() {
            return InstallOutcome::Unsupported {
                detail: format!("{display} is not supported on this platform."),
            };
        }
        if !(self.spec.binary_available)() {
            return InstallOutcome::Unsupported {
                detail: format!("{display} is not installed on this device."),
            };
        }
        let source = self.bundle_dir.join(file.bundle_relative_file);
        let bytes = match std::fs::read(&source) {
            Ok(bytes) => bytes,
            Err(_) => {
                return InstallOutcome::Failed {
                    detail: format!("The bundled {display} App Server plugin is missing."),
                }
            }
        };
        let target = self.home.join(file.install_relative_path);
        if !repair && std::fs::read(&target).ok().as_deref() == Some(bytes.as_slice()) {
            return InstallOutcome::AlreadyInstalled;
        }
        match write_plugin_file(&target, &bytes) {
            Ok(()) => InstallOutcome::Installed {
                restart_required: true,
            },
            Err(_) => InstallOutcome::Failed {
                detail: format!("The {display} App Server plugin could not be written."),
            },
        }
    }

    async fn install_inner(&self, profile: &str, repair: bool) -> Result<bool, String> {
        let path = profile_dir(self.spec, &self.home, profile);
        let installed = installed_app_server(self.spec, &path);
        let cleanup = previous_plugin_installed(self.spec, &path);
        if !repair && !cleanup && installed.as_ref().is_some_and(|item| item.compatible) {
            return Ok(false);
        }
        let target = if repair || !installed.as_ref().is_some_and(|item| item.compatible) {
            Some(self.prepare_bundle()?)
        } else {
            None
        };
        if cleanup {
            for legacy in self.spec.legacy_packages {
                self.command(profile, "remove", legacy).await?;
            }
            if previous_plugin_installed(self.spec, &path) {
                return Err(format!(
                    "{} still has the previous plugin installed. Remove it before retrying.",
                    self.spec.display_name
                ));
            }
        }
        if let Some(target) = &target {
            self.command(profile, "add", &target.path().to_string_lossy())
                .await?;
        }
        if !installed_app_server(self.spec, &path).is_some_and(|item| item.compatible) {
            return Err(format!(
                "{} did not record a compatible App Server installation.",
                self.spec.display_name
            ));
        }
        if let Some(target) = target {
            // The product may keep a link to the package source after
            // installation succeeds.
            target.keep();
        }
        // An endpoint can confirm plugin startup only after the profile loads
        // it. A profile that has yet to load the package is indistinguishable
        // from an offline profile by socket discovery alone.
        Ok(true)
    }

    pub(crate) async fn uninstall(&self, profile: &str) -> Result<(), String> {
        match self.spec.install {
            InstallStrategy::PackageManager => self.uninstall_package_manager(profile).await,
            InstallStrategy::FileCopy(file) => self.uninstall_file(file),
        }
    }

    async fn uninstall_package_manager(&self, profile: &str) -> Result<(), String> {
        if !valid_profile_name(self.spec, profile)
            || !profile_dir(self.spec, &self.home, profile).is_dir()
        {
            return Err(format!(
                "The {} profile is unavailable.",
                self.spec.display_name
            ));
        }
        self.command(profile, "remove", self.spec.plugin_package)
            .await
    }

    fn uninstall_file(&self, file: &FileInstallSpec) -> Result<(), String> {
        let target = self.home.join(file.install_relative_path);
        match std::fs::remove_file(&target) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(format!(
                "The {} App Server plugin could not be removed.",
                self.spec.display_name
            )),
        }
    }

    fn prepare_bundle(&self) -> Result<PreparedBundle, String> {
        let display = self.spec.display_name;
        if !compatible_manifest(self.spec, &self.bundle_dir.join("package.json")) {
            return Err(format!(
                "The bundled {display} App Server manifest is invalid."
            ));
        }
        #[cfg(windows)]
        let native_binaries = ["win32-x64", "win32-arm64"]
            .into_iter()
            .map(|arch| {
                PathBuf::from("bin")
                    .join(arch)
                    .join(self.spec.pipe_executable_rel)
            })
            .filter(|path| self.bundle_dir.join(path).is_file())
            .collect::<Vec<_>>();
        #[cfg(windows)]
        if native_binaries.is_empty() {
            return Err(format!(
                "The bundled {display} App Server is missing its Windows pipe component."
            ));
        }
        let Some(cache) = &self.cache else {
            return Ok(PreparedBundle {
                path: self.bundle_dir.clone(),
                temp: None,
            });
        };
        std::fs::create_dir_all(cache)
            .map_err(|_| format!("The {display} App Server package cache is unavailable."))?;
        let prepared = tempfile::Builder::new()
            .prefix(self.spec.install_hooks.install_cache_prefix)
            .tempdir_in(cache)
            .map_err(|_| format!("The {display} App Server package could not be prepared."))?;
        for file in self.spec.bundle_layout.files {
            std::fs::copy(self.bundle_dir.join(file), prepared.path().join(file))
                .map_err(|_| format!("The {display} App Server package could not be copied."))?;
        }
        for (directory, extension) in self.spec.bundle_layout.directories {
            let destination = prepared.path().join(directory);
            std::fs::create_dir(&destination)
                .map_err(|_| format!("The {display} App Server package could not be prepared."))?;
            let modules = std::fs::read_dir(self.bundle_dir.join(directory))
                .map_err(|_| format!("The {display} App Server package is incomplete."))?;
            for module in modules {
                let module = module.map_err(|_| {
                    format!("The {display} App Server package could not be copied.")
                })?;
                if module
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == *extension)
                {
                    std::fs::copy(module.path(), destination.join(module.file_name())).map_err(
                        |_| format!("The {display} App Server package could not be copied."),
                    )?;
                }
            }
        }
        for dependency in self.spec.bundle_layout.dependencies {
            stage_dependency(display, &self.bundle_dir, prepared.path(), dependency)?;
        }
        if !self.spec.bundle_layout.dependencies.is_empty() {
            strip_staged_dependencies(
                display,
                &prepared.path().join("package.json"),
                self.spec.bundle_layout.dependencies,
            )?;
        }
        #[cfg(windows)]
        for relative in native_binaries {
            let target = prepared.path().join(&relative);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|_| "The Windows pipe component could not be prepared.")?;
            }
            std::fs::copy(self.bundle_dir.join(relative), target)
                .map_err(|_| "The Windows pipe component could not be copied.")?;
        }
        Ok(PreparedBundle {
            path: prepared.path().to_path_buf(),
            temp: Some(prepared),
        })
    }

    async fn command(&self, profile: &str, action: &str, package: &str) -> Result<(), String> {
        if action == "add" {
            if let Some(offline_command) = self.spec.install_hooks.offline_command {
                let offline_args = offline_command(profile, action, package);
                let result = self
                    .runner
                    .run(&self.executable, &offline_args, &self.home)
                    .await?;
                if result.success {
                    return Ok(());
                }
                if !(self.spec.install_hooks.is_offline_miss)(&result.stdout, &result.stderr) {
                    return Err((self.spec.install_hooks.command_failure)(
                        &result.stdout,
                        &result.stderr,
                    ));
                }
            }
        }
        let args = (self.spec.plugin_command)(profile, action, package);
        let result = self.runner.run(&self.executable, &args, &self.home).await?;
        if result.success {
            Ok(())
        } else {
            Err((self.spec.install_hooks.command_failure)(
                &result.stdout,
                &result.stderr,
            ))
        }
    }
}

pub(crate) fn installed_app_server(
    spec: &ProductSpec,
    profile: &Path,
) -> Option<InstalledAppServer> {
    let root = profile.join("node_modules").join(spec.plugin_package);
    let manifest_path = root.join("package.json");
    let package_manifest = manifest(&manifest_path);
    let resolved = package_manifest
        .as_ref()
        .filter(|value| value["name"] == spec.plugin_package);
    if let Some(resolved) = resolved {
        return Some(InstalledAppServer {
            version: resolved["version"].as_str().map(str::to_owned),
            compatible: protocol_compatible(spec, resolved),
        });
    }
    package_present(profile, spec.plugin_package).then_some(InstalledAppServer {
        version: None,
        compatible: false,
    })
}

/// Absolute install path of a single-file plugin, for file-copy products.
pub fn file_install_path(spec: &ProductSpec, home: &Path) -> Option<PathBuf> {
    match spec.install {
        InstallStrategy::FileCopy(file) => Some(home.join(file.install_relative_path)),
        InstallStrategy::PackageManager => None,
    }
}

/// Detect the installed single-file plugin and its marker version.
///
/// `Some` means the plugin file exists (even when its marker is unreadable or
/// malformed, in which case `version` is `None` and health treats it as a stale
/// install). `None` means no file is installed.
pub fn installed_file_plugin(spec: &ProductSpec, home: &Path) -> Option<InstalledFilePlugin> {
    let InstallStrategy::FileCopy(file) = spec.install else {
        return None;
    };
    let path = home.join(file.install_relative_path);
    if !path.is_file() {
        return None;
    }
    let version = std::fs::read_to_string(&path)
        .ok()
        .and_then(|contents| parse_version_marker(&contents, file.version_marker));
    Some(InstalledFilePlugin { version })
}

/// Parse `version=<semver>` from the first-line metadata marker.
///
/// The plugin file is never executed; Rust only reads this one line. A marker
/// that is missing, malformed or carries a non-semver token yields `None`.
pub fn parse_version_marker(contents: &str, marker: &str) -> Option<String> {
    let marker = marker.trim_end();
    if marker.is_empty() {
        return None;
    }
    let line = contents.lines().next()?.trim_end();
    let rest = line.strip_prefix(marker)?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    rest.split_whitespace()
        .filter_map(|token| token.strip_prefix("version="))
        .find_map(valid_version)
}

fn valid_version(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let valid = !value.is_empty()
        && value.len() <= 64
        && bytes.first().is_some_and(u8::is_ascii_digit)
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b".+-".contains(byte));
    valid.then(|| value.to_owned())
}

/// Write `bytes` to `target` atomically: private parent directories, a 0644
/// temporary file in the same directory, then a rename over the target.
fn write_plugin_file(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = target.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "plugin target has no parent",
        )
    })?;
    create_private_directories(parent)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".whalerein-plugin-")
        .tempfile_in(parent)?;
    temp.write_all(bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o644))?;
    }
    temp.persist(target)?;
    Ok(())
}

/// Create `path` and any missing ancestors with mode 0700 on Unix.
fn create_private_directories(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        create_private_directories(parent)?;
    }
    std::fs::create_dir(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub(crate) fn previous_plugin_installed(spec: &ProductSpec, profile: &Path) -> bool {
    (spec.install_hooks.legacy_conflict)(profile)
}

/// Whether a package is installed or declared by a profile.
///
/// Shared with product install hooks that need to inspect legacy packages.
pub fn package_present(profile: &Path, package: &str) -> bool {
    profile
        .join("node_modules")
        .join(package)
        .symlink_metadata()
        .is_ok()
        || manifest(&profile.join("package.json"))
            .is_some_and(|value| value["dependencies"].get(package).is_some())
}

fn compatible_manifest(spec: &ProductSpec, path: &Path) -> bool {
    manifest(path).is_some_and(|value| {
        value["name"] == spec.plugin_package && protocol_compatible(spec, &value)
    })
}

fn protocol_compatible(spec: &ProductSpec, manifest: &Value) -> bool {
    // A different package version means the installed files are stale even when
    // the wire protocol still matches: health reports `Update` and a repair
    // reinstalls the bundled package so an upgraded bundled plugin replaces the
    // old one instead of being silently accepted.
    manifest[spec.plugin_protocol_key].as_u64() == Some(spec.plugin_protocol)
        && manifest["version"].as_str() == Some((spec.bundle_version)())
}

/// Stage one bundle dependency under `<bundle>/node_modules/<package>`.
fn stage_dependency(
    display: &str,
    bundle_dir: &Path,
    prepared: &Path,
    dependency: &crate::spec::BundleDependency,
) -> Result<(), String> {
    let source = dependency
        .sources
        .iter()
        .map(|candidate| bundle_dir.join(candidate))
        .find(|candidate| candidate.is_dir())
        .ok_or_else(|| {
            format!(
                "The {display} App Server package dependency {} is missing.",
                dependency.package
            )
        })?;
    let target = prepared.join("node_modules").join(dependency.package);
    for file in dependency.files {
        let destination = target.join(file);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|_| {
                format!("The {display} App Server package dependency could not be prepared.")
            })?;
        }
        std::fs::copy(source.join(file), destination).map_err(|_| {
            format!(
                "The {display} App Server package dependency {} is incomplete.",
                dependency.package
            )
        })?;
    }
    for (directory, extension) in dependency.directories {
        copy_extension_tree(&source.join(directory), &target.join(directory), extension).map_err(
            |_| {
                format!(
                    "The {display} App Server package dependency {} is incomplete.",
                    dependency.package
                )
            },
        )?;
    }
    Ok(())
}

/// Copy every file below `source` whose extension matches, keeping its relative
/// path so nested module directories keep resolving.
fn copy_extension_tree(source: &Path, target: &Path, extension: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let destination = target.join(entry.file_name());
        if path.is_dir() {
            copy_extension_tree(&path, &destination, extension)?;
        } else if path.extension().is_some_and(|ext| ext == extension) {
            std::fs::copy(&path, &destination)?;
        }
    }
    Ok(())
}

/// Remove already-staged bundled dependencies from the prepared `package.json`
/// so package managers that resolve local paths via `file:` do not query a
/// remote registry for packages already placed in `node_modules/`.
fn strip_staged_dependencies(
    display: &str,
    manifest_path: &Path,
    dependencies: &[crate::spec::BundleDependency],
) -> Result<(), String> {
    let mut value = manifest(manifest_path)
        .ok_or_else(|| format!("The bundled {display} App Server manifest is invalid."))?;
    let Some(object) = value.as_object_mut() else {
        return Ok(());
    };
    let mut changed = false;
    let remove_empty = if let Some(deps) = object
        .get_mut("dependencies")
        .and_then(Value::as_object_mut)
    {
        for dependency in dependencies {
            if deps.remove(dependency.package).is_some() {
                changed = true;
            }
        }
        deps.is_empty()
    } else {
        false
    };
    if remove_empty {
        object.remove("dependencies");
    }
    if changed {
        let bytes = serde_json::to_vec_pretty(&value)
            .map_err(|_| format!("The {display} App Server package could not be prepared."))?;
        std::fs::write(manifest_path, bytes)
            .map_err(|_| format!("The {display} App Server package could not be prepared."))?;
    }
    Ok(())
}

fn manifest(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}
