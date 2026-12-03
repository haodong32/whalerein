//! Local DSH profile and runtime paths.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

pub const PLUGIN_PACKAGE: &str = "@whalerein/dsh-app-server";
pub const BUNDLE_VERSION: &str = env!("WHALEREIN_DSH_APP_SERVER_VERSION");

pub fn resolve_dsh_home(explicit: Option<&Path>) -> Option<PathBuf> {
    explicit
        .filter(|path| !path.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| env_path("DSH_HOME"))
        .or_else(|| {
            env_path("HOME")
                .or_else(|| env_path("USERPROFILE"))
                .map(|home| home.join(".dsh"))
        })
}

pub(crate) fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn runtime_dir() -> Option<PathBuf> {
    env_path("DSH_APP_SERVER_RUN_DIR").or_else(default_runtime_dir)
}

#[cfg(target_os = "macos")]
fn default_runtime_dir() -> Option<PathBuf> {
    env_path("HOME").map(|home| home.join(".dsh-as"))
}

#[cfg(target_os = "linux")]
fn default_runtime_dir() -> Option<PathBuf> {
    env_path("XDG_RUNTIME_DIR")
        .or_else(|| env_path("HOME").map(|home| home.join(".cache")))
        .map(|base| base.join("dsh-as"))
}

#[cfg(windows)]
fn default_runtime_dir() -> Option<PathBuf> {
    env_path("LOCALAPPDATA")
        .or_else(|| env_path("USERPROFILE").map(|home| home.join("AppData").join("Local")))
        .map(|home| home.join("dsh-app-server").join("run"))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn default_runtime_dir() -> Option<PathBuf> {
    None
}

pub(crate) fn profile_dir(home: &Path, profile: &str) -> PathBuf {
    home.join("profiles").join(profile)
}

pub(crate) fn valid_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !matches!(name, "." | ".." | "node_modules")
        && !name.contains(['/', '\\', ':', '\0'])
}

pub(crate) fn valid_profile_id(id: &str) -> bool {
    matches!(id.len(), 32 | 36 | 64)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        && id.bytes().any(|byte| byte.is_ascii_hexdigit())
}

#[cfg(windows)]
pub(crate) fn canonical_profile_path(path: &Path) -> std::io::Result<PathBuf> {
    dunce::canonicalize(path)
}

#[cfg(not(windows))]
pub(crate) fn canonical_profile_path(path: &Path) -> std::io::Result<PathBuf> {
    path.canonicalize()
}

pub(crate) fn offline_profile_id(profile: &Path) -> Option<String> {
    match std::fs::read_to_string(profile.join("run").join("profile-id")) {
        Ok(value) if valid_profile_id(value.trim()) => Some(value.trim().into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let path = canonical_profile_path(profile).ok()?;
            Some(hex::encode(Sha256::digest(
                path.as_os_str().as_encoded_bytes(),
            )))
        }
        _ => None,
    }
}
