//! DSH home, profile and bridge state paths.
//!
//! Discovery never trusts a path supplied by a remote peer. Every path used
//! here is either derived from the operator's DSH home or from a directory this
//! process created with owner-only permissions.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

/// Directory under the DSH home holding Hub bridge registrations.
pub const BRIDGE_DIR: &str = "whalerein-hub";
/// Directory under the DSH home holding every profile.
pub const PROFILES_DIR: &str = "profiles";
/// Package name of the thin plugin. One dependency entry identifies an install.
pub const PLUGIN_PACKAGE: &str = "@whalerein/hub-dsh-bridge";
/// Version of the bundled plugin source.
pub const BUNDLE_VERSION: &str = env!("WHALEREIN_DSH_BRIDGE_VERSION");

/// Resolve the DSH home: explicit override, then `$DSH_HOME`, then `~/.dsh`.
pub fn resolve_dsh_home(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit.filter(|path| !path.as_os_str().is_empty()) {
        return Some(path.to_path_buf());
    }
    if let Some(value) = std::env::var_os("DSH_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(value));
    }
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| PathBuf::from(home).join(".dsh"))
}

pub fn profiles_dir(home: &Path) -> PathBuf {
    home.join(PROFILES_DIR)
}

pub fn profile_dir(home: &Path, profile: &str) -> PathBuf {
    profiles_dir(home).join(profile)
}

pub fn bridge_dir(home: &Path) -> PathBuf {
    home.join(BRIDGE_DIR)
}

pub fn instances_dir(home: &Path) -> PathBuf {
    bridge_dir(home).join("instances")
}

/// Stable, product-local registration key for one profile. It never appears in a
/// public identifier.
pub fn registration_key(profile_dir: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(normalize_path(profile_dir).as_bytes());
    hex::encode(&hasher.finalize()[..16])
}

const PROFILE_AGENT_ID: &str = ".whalerein-agent-id";

fn canonical_profile_key(profile: &Path) -> std::io::Result<String> {
    let canonical = profile.canonicalize()?;
    let mut digest = Sha256::new();
    digest.update(b"whalerein/dsh/profile/v1\0");
    digest.update(canonical.as_os_str().as_encoded_bytes());
    Ok(hex::encode(digest.finalize()))
}

pub(crate) fn agent_key(profile: &Path) -> std::io::Result<String> {
    match std::fs::read_to_string(profile.join(PROFILE_AGENT_ID)) {
        Ok(value) => {
            let key = value.trim();
            if key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid DSH Agent identity file",
                ));
            }
            Ok(key.to_ascii_lowercase())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            canonical_profile_key(profile)
        }
        Err(error) => Err(error),
    }
}

/// Only installation writes this file. Persisting the same value as the path
/// fallback preserves identity for profiles that were previously discovered.
pub(crate) fn persist_agent_key(profile: &Path) -> std::io::Result<()> {
    let identity_file = profile.join(PROFILE_AGENT_ID);
    if identity_file.try_exists()? {
        return agent_key(profile).map(|_| ());
    }
    write_private_file(&identity_file, canonical_profile_key(profile)?.as_bytes())
}

/// A file-name-safe instance key derived from a random instance id and profile.
pub fn instance_file_stem(profile: &str, instance_id: &str) -> String {
    let safe_profile: String = profile
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let safe_instance: String = instance_id
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
        .take(64)
        .collect();
    format!("{safe_profile}-{safe_instance}")
}

/// Reject a profile name that could escape the profiles directory.
pub fn valid_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name != "node_modules"
        && !name.contains('/')
        && !name.contains('\\')
}

/// Join `candidate` under `root` only when the result stays inside `root`.
pub fn confined_join(root: &Path, candidate: &Path) -> Option<PathBuf> {
    let mut out = root.to_path_buf();
    for component in candidate.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if out.starts_with(root) {
        Some(out)
    } else {
        None
    }
}

/// Render a path for diagnostics without exposing the operator's home.
pub fn redact_path(home: &Path, path: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(relative) => {
            let rendered = relative.to_string_lossy();
            if rendered.is_empty() {
                "$DSH_HOME".to_string()
            } else {
                format!("$DSH_HOME/{rendered}")
            }
        }
        Err(_) => match path.file_name().and_then(OsStr::to_str) {
            Some(name) => format!("<external>/{name}"),
            None => "<external>".to_string(),
        },
    }
}

/// Normalize a path lexically so equal directories hash equally.
pub fn normalize_path(path: &Path) -> String {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out.to_string_lossy().into_owned()
}

/// Create an owner-only directory. On Unix this is the same-user fence for the
/// local bridge channel; Windows protects the profile directory through the
/// user profile ACL.
pub fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Write a file with owner-only permissions using a temporary sibling and rename.
pub fn write_private_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no parent")
    })?;
    create_private_dir(parent)?;
    let temp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(OsStr::to_str).unwrap_or("file")
    ));
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(contents)?;
        file.sync_all()?;
    }
    std::fs::rename(&temp, path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_names_cannot_escape_the_profiles_directory() {
        assert!(valid_profile_name("web"));
        assert!(!valid_profile_name("../web"));
        assert!(!valid_profile_name("a/b"));
        assert!(!valid_profile_name(""));
        assert!(!valid_profile_name("node_modules"));
    }

    #[test]
    fn confined_join_rejects_absolute_and_parent_components() {
        let root = Path::new("/home/user/.dsh/whalerein-hub/instances");
        assert_eq!(
            confined_join(root, Path::new("a/b.json")),
            Some(root.join("a/b.json"))
        );
        assert!(confined_join(root, Path::new("/etc/passwd")).is_none());
        assert!(confined_join(root, Path::new("../escape.json")).is_none());
    }

    #[test]
    fn redaction_hides_the_home_directory() {
        let home = Path::new("/home/user/.dsh");
        assert_eq!(
            redact_path(home, &home.join("profiles/web")),
            "$DSH_HOME/profiles/web"
        );
        assert_eq!(
            redact_path(home, Path::new("/tmp/other/bridge.sock")),
            "<external>/bridge.sock"
        );
    }

    #[test]
    fn instance_file_stem_is_filename_safe() {
        let stem = instance_file_stem("web/../x", "ab-cd");
        assert!(!stem.contains('/'));
        assert!(stem.contains("ab-cd"));
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn fallback_follows_the_canonical_profile_until_the_key_is_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original");
        let moved = dir.path().join("moved");
        std::fs::create_dir(&original).unwrap();
        let first = agent_key(&original).unwrap();
        std::fs::rename(&original, &moved).unwrap();
        let second = agent_key(&moved).unwrap();
        assert_ne!(first, second);

        persist_agent_key(&moved).unwrap();
        assert_eq!(second, agent_key(&moved).unwrap());
        persist_agent_key(&moved).unwrap();
        std::fs::rename(&moved, &original).unwrap();
        assert_eq!(second, agent_key(&original).unwrap());
    }

    #[test]
    fn identity_file_corruption_does_not_silently_use_the_path_fallback() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(PROFILE_AGENT_ID), "invalid profile key").unwrap();
        assert!(agent_key(dir.path()).is_err());
        assert!(persist_agent_key(dir.path()).is_err());
    }
}
