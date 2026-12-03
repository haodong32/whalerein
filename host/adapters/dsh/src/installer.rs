//! DSH App Server installation through DSH's profile plugin manager.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::paths::{profile_dir, valid_profile_name, PLUGIN_PACKAGE};
use crate::protocol::PROTOCOL_VERSION;

const PREVIOUS_PLUGIN: &str = "@whalerein/hub-dsh-bridge";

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

fn install_failure(result: &CommandOutput) -> String {
    // Node prints the throwing source line and stack before the actual cause.
    // Preserve the actionable package name without exposing paths or stderr.
    let output = result.stderr.lines().chain(result.stdout.lines());
    let missing = output.clone().find_map(|line| {
        let (_, rest) = line.split_once("cannot resolve profile bundle \"")?;
        let (name, _) = rest.split_once('"')?;
        (!name.is_empty()
            && name.len() <= 214
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"@/._-".contains(&byte)))
        .then_some(name)
    });
    if let Some(name) = missing {
        return format!(
            "DSH cannot load the profile plugin {name}. Restore that plugin in DSH, then retry App Server installation."
        );
    }
    if output
        .clone()
        .any(|line| line.contains("pnpm was not found"))
    {
        return "DSH could not find pnpm. Make pnpm available to this DSH installation and retry."
            .into();
    }
    if let Some(code) = output.flat_map(str::split_whitespace).find(|word| {
        word.starts_with("ERR_PNPM_")
            && word.len() <= 96
            && word
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
    }) {
        return format!(
            "DSH could not install the App Server ({code}). Check this profile in the DSH plugin manager and retry."
        );
    }
    "DSH could not install the App Server. Check this profile in the DSH plugin manager and retry."
        .into()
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
            let output = command.args(&args).env("DSH_HOME", &home).output();
            #[cfg(windows)]
            let output = output.or_else(|error| {
                if program == "dsh" && error.kind() == std::io::ErrorKind::NotFound {
                    return std::process::Command::new("dsh.cmd")
                        .args(&args)
                        .env("DSH_HOME", &home)
                        .output();
                }
                Err(error)
            });
            let output =
                output.map_err(|_| "DSH could not be started for plugin setup".to_string())?;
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
    cache: Option<PathBuf>,
    dsh_bin: String,
    runner: Arc<dyn CommandRunner>,
}

#[derive(Clone, Debug)]
pub(crate) struct InstalledAppServer {
    pub version: Option<String>,
    pub compatible: bool,
}

impl PluginInstaller {
    pub(crate) fn new(
        home: PathBuf,
        bundle_dir: PathBuf,
        cache: Option<PathBuf>,
        dsh_bin: String,
        runner: Arc<dyn CommandRunner>,
    ) -> Self {
        Self {
            home,
            bundle_dir,
            cache,
            dsh_bin,
            runner,
        }
    }

    pub async fn install(&self, profile: &str, repair: bool) -> InstallOutcome {
        if !valid_profile_name(profile) || !profile_dir(&self.home, profile).is_dir() {
            return InstallOutcome::Unsupported {
                detail: "The DSH profile does not exist. Open it once first.".into(),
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

    async fn install_inner(&self, profile: &str, repair: bool) -> Result<bool, String> {
        let path = profile_dir(&self.home, profile);
        let installed = installed_app_server(&path);
        let cleanup = previous_plugin_installed(&path);
        if !repair && !cleanup && installed.as_ref().is_some_and(|item| item.compatible) {
            return Ok(false);
        }
        let target = if repair || !installed.as_ref().is_some_and(|item| item.compatible) {
            Some(self.prepare_bundle()?)
        } else {
            None
        };
        if cleanup {
            self.command(profile, "remove", PREVIOUS_PLUGIN).await?;
            if previous_plugin_installed(&path) {
                return Err(
                    "DSH still has the previous plugin installed. Remove it before retrying."
                        .into(),
                );
            }
        }
        if let Some(target) = target {
            self.command(profile, "add", &target.to_string_lossy())
                .await?;
        }
        if !installed_app_server(&path).is_some_and(|item| item.compatible) {
            return Err("DSH did not record a compatible App Server installation.".into());
        }
        // An endpoint can confirm plugin startup only after the profile loads it.
        // A profile that has yet to load the package is indistinguishable from
        // an offline profile by socket discovery alone.
        Ok(true)
    }

    pub(crate) async fn uninstall(&self, profile: &str) -> Result<(), String> {
        if !valid_profile_name(profile) || !profile_dir(&self.home, profile).is_dir() {
            return Err("The DSH profile is unavailable.".into());
        }
        self.command(profile, "remove", PLUGIN_PACKAGE).await
    }

    fn prepare_bundle(&self) -> Result<PathBuf, String> {
        if !compatible_manifest(&self.bundle_dir.join("package.json")) {
            return Err("The bundled DSH App Server manifest is invalid.".into());
        }
        #[cfg(windows)]
        let native_binaries = ["win32-x64", "win32-arm64"]
            .into_iter()
            .map(|arch| {
                PathBuf::from("bin")
                    .join(arch)
                    .join("dsh-app-server-pipe.exe")
            })
            .filter(|path| self.bundle_dir.join(path).is_file())
            .collect::<Vec<_>>();
        #[cfg(windows)]
        if native_binaries.is_empty() {
            return Err("The bundled DSH App Server is missing its Windows pipe component.".into());
        }
        let Some(cache) = &self.cache else {
            return Ok(self.bundle_dir.clone());
        };
        std::fs::create_dir_all(cache)
            .map_err(|_| "The DSH App Server package cache is unavailable.")?;
        let prepared = tempfile::Builder::new()
            .prefix("app-server-")
            .tempdir_in(cache)
            .map_err(|_| "The DSH App Server package could not be prepared.")?;
        for file in ["index.js", "package.json", "cordis.patch.yml", "icon.svg"] {
            std::fs::copy(self.bundle_dir.join(file), prepared.path().join(file))
                .map_err(|_| "The DSH App Server package could not be copied.")?;
        }
        for (directory, extension) in [("src", "js"), ("locale", "json")] {
            let destination = prepared.path().join(directory);
            std::fs::create_dir(&destination)
                .map_err(|_| "The DSH App Server package could not be prepared.")?;
            let modules = std::fs::read_dir(self.bundle_dir.join(directory))
                .map_err(|_| "The DSH App Server package is incomplete.")?;
            for module in modules {
                let module =
                    module.map_err(|_| "The DSH App Server package could not be copied.")?;
                if module
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == extension)
                {
                    std::fs::copy(module.path(), destination.join(module.file_name()))
                        .map_err(|_| "The DSH App Server package could not be copied.")?;
                }
            }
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
        // DSH may keep a link to the package source.
        Ok(prepared.keep())
    }

    async fn command(&self, profile: &str, action: &str, package: &str) -> Result<(), String> {
        let args = ["plugin", "--profile", profile, action, package].map(str::to_owned);
        let result = self.runner.run(&self.dsh_bin, &args, &self.home).await?;
        if result.success {
            Ok(())
        } else {
            Err(install_failure(&result))
        }
    }
}

pub(crate) fn installed_app_server(profile: &Path) -> Option<InstalledAppServer> {
    let root = profile.join("node_modules").join(PLUGIN_PACKAGE);
    let manifest_path = root.join("package.json");
    let package_manifest = manifest(&manifest_path);
    let resolved = package_manifest
        .as_ref()
        .filter(|value| value["name"] == PLUGIN_PACKAGE);
    if let Some(resolved) = resolved {
        return Some(InstalledAppServer {
            version: resolved["version"].as_str().map(str::to_owned),
            compatible: protocol_compatible(resolved),
        });
    }
    package_present(profile, PLUGIN_PACKAGE).then_some(InstalledAppServer {
        version: None,
        compatible: false,
    })
}

pub(crate) fn previous_plugin_installed(profile: &Path) -> bool {
    package_present(profile, PREVIOUS_PLUGIN)
}

fn package_present(profile: &Path, package: &str) -> bool {
    profile
        .join("node_modules")
        .join(package)
        .symlink_metadata()
        .is_ok()
        || manifest(&profile.join("package.json")).is_some_and(|value| {
            value["dependencies"].get(package).is_some()
                || value["dsh"]["profile"]["bundles"]
                    .as_array()
                    .is_some_and(|bundles| bundles.iter().any(|bundle| bundle == package))
        })
}

fn compatible_manifest(path: &Path) -> bool {
    manifest(path)
        .is_some_and(|value| value["name"] == PLUGIN_PACKAGE && protocol_compatible(&value))
}

fn protocol_compatible(manifest: &Value) -> bool {
    manifest["dshAppServerProtocol"].as_u64() == Some(PROTOCOL_VERSION.into())
}

fn manifest(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}
