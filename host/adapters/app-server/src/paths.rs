//! Product profile and runtime paths.
//!
//! Every directory name and environment variable comes from App Server spec;
//! this module only knows the generic shape (home -> profiles/<name>, one
//! owner-only runtime directory per OS).

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::spec::ProductSpec;

pub(crate) fn resolve_product_home(spec: &ProductSpec, explicit: Option<&Path>) -> Option<PathBuf> {
    explicit
        .filter(|path| !path.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| match spec.home_resolver {
            Some(resolve) => resolve(),
            None => env_paths(spec.home_envs).or_else(|| {
                env_path("HOME")
                    .or_else(|| env_path("USERPROFILE"))
                    .map(|home| home.join(spec.home_dir_name))
            }),
        })
}

pub(crate) fn env_paths(names: &[&str]) -> Option<PathBuf> {
    names.iter().find_map(|name| env_path(name))
}

pub(crate) fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Generic runtime-directory override shared by every product. The JS kit and
/// the native adapter must agree on this name.
pub const RUN_DIR_ENV: &str = "WHALEREIN_APP_SERVER_RUN_DIR";

pub(crate) fn runtime_dir(spec: &ProductSpec) -> Option<PathBuf> {
    env_path(RUN_DIR_ENV)
        .or_else(|| env_paths(spec.runtime_envs))
        .or_else(|| runtime_root().map(|root| root.join(spec.runtime_dir_name)))
}

#[cfg(target_os = "macos")]
fn runtime_root() -> Option<PathBuf> {
    env_path("HOME").map(|home| home.join(".whalerein-as"))
}

#[cfg(target_os = "linux")]
fn runtime_root() -> Option<PathBuf> {
    env_path("XDG_RUNTIME_DIR")
        .or_else(|| env_path("HOME").map(|home| home.join(".cache")))
        .map(|base| base.join("whalerein-as"))
}

#[cfg(windows)]
fn runtime_root() -> Option<PathBuf> {
    env_path("LOCALAPPDATA")
        .or_else(|| env_path("USERPROFILE").map(|home| home.join("AppData").join("Local")))
        .map(|home| home.join("whalerein-app-server").join("run"))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn runtime_root() -> Option<PathBuf> {
    None
}

/// Directories scanned in addition to the effective runtime directory so
/// endpoints published by pre-upgrade product versions are still discovered.
pub(crate) fn legacy_runtime_dirs(spec: &ProductSpec) -> Vec<PathBuf> {
    (spec.legacy_runtime_dirs)()
}

pub(crate) fn profile_dir(spec: &ProductSpec, home: &Path, profile: &str) -> PathBuf {
    home.join(spec.profiles_dir).join(profile)
}

pub(crate) fn valid_profile_name(spec: &ProductSpec, name: &str) -> bool {
    (spec.install_hooks.valid_profile_name)(name)
}

pub(crate) fn valid_profile_id(spec: &ProductSpec, id: &str) -> bool {
    (spec.install_hooks.valid_profile_id)(id)
}

#[cfg(windows)]
pub(crate) fn canonical_profile_path(path: &Path) -> std::io::Result<PathBuf> {
    dunce::canonicalize(path)
}

#[cfg(not(windows))]
pub(crate) fn canonical_profile_path(path: &Path) -> std::io::Result<PathBuf> {
    path.canonicalize()
}

pub(crate) fn offline_profile_id(spec: &ProductSpec, profile: &Path) -> Option<String> {
    match std::fs::read_to_string(profile.join("run").join("profile-id")) {
        Ok(value) if valid_profile_id(spec, value.trim()) => Some(value.trim().into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let path = canonical_profile_path(profile).ok()?;
            Some(hex::encode(Sha256::digest(
                path.as_os_str().as_encoded_bytes(),
            )))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::test_spec;

    #[test]
    fn env_lookup_ignores_missing_and_empty_values() {
        assert!(env_path("PATH").is_some());
        assert!(env_path("WHALEREIN_TEST_UNSET_VARIABLE").is_none());
        assert_eq!(
            env_paths(&["WHALEREIN_TEST_UNSET_VARIABLE", "PATH"]).as_deref(),
            env_path("PATH").as_deref()
        );
        assert!(env_paths(&["WHALEREIN_TEST_UNSET_VARIABLE"]).is_none());
    }

    #[test]
    fn product_home_prefers_the_explicit_override_then_the_default_layout() {
        let spec = test_spec();
        assert_eq!(
            resolve_product_home(spec, Some(Path::new("/tmp/explicit"))),
            Some(PathBuf::from("/tmp/explicit"))
        );
        let default = resolve_product_home(spec, None).expect("HOME fallback");
        assert!(default.ends_with(spec.home_dir_name));
        assert!(resolve_product_home(spec, Some(Path::new(""))).is_some());
    }

    #[test]
    fn runtime_directory_is_product_scoped() {
        let spec = test_spec();
        let runtime = runtime_dir(spec).expect("platform runtime root");
        assert!(runtime.ends_with(spec.runtime_dir_name));
        assert_eq!(
            profile_dir(spec, Path::new("/home"), "work"),
            Path::new("/home/profiles/work")
        );
        assert!(valid_profile_name(spec, "work"));
        assert!(!valid_profile_name(spec, "../work"));
        assert!(valid_profile_id(spec, &"a".repeat(32)));
        assert!(!valid_profile_id(spec, "short"));
    }

    #[test]
    fn offline_profile_ids_prefer_the_durable_file_then_the_path_hash() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("profiles").join("work");
        std::fs::create_dir_all(profile.join("run")).unwrap();
        let id = "1".repeat(32);
        std::fs::write(profile.join("run").join("profile-id"), format!("{id}\n")).unwrap();
        assert_eq!(offline_profile_id(test_spec(), &profile), Some(id));
        std::fs::write(profile.join("run").join("profile-id"), "not-a-profile-id").unwrap();
        assert!(offline_profile_id(test_spec(), &profile).is_none());
        std::fs::remove_file(profile.join("run").join("profile-id")).unwrap();
        let hashed = offline_profile_id(test_spec(), &profile).expect("hash fallback");
        assert_eq!(hashed.len(), 64);
        assert!(canonical_profile_path(&profile).is_ok());
        let canonical = canonical_profile_path(&profile).unwrap();
        assert!(canonical.is_absolute());
    }
}
