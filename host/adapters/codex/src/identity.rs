//! Registration, incarnation and endpoint identity.
//!
//! A durable registration binds a product to a proven data root and endpoint
//! fingerprint. An incarnation is a separate, fresh runtime fact. Public
//! identifiers never contain these values; they stay adapter-private.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::protocol::PRODUCT_KEY;

const REGISTRATION_DOMAIN: &str = "whalerein/codex/registration/v1";
const INCARNATION_DOMAIN: &str = "whalerein/codex/incarnation/v1";

pub(crate) fn sha256_hex(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0u8]);
    }
    hex::encode(hasher.finalize())
}

/// Stable registration key over the data root and endpoint fingerprint. This is
/// a product-local key used for enrollment lookups, never a public identifier.
pub(crate) fn registration_key(descriptor: &str, data_root: &Path) -> String {
    let root = data_root
        .canonicalize()
        .unwrap_or_else(|_| data_root.to_path_buf());
    sha256_hex(&[
        REGISTRATION_DOMAIN,
        PRODUCT_KEY,
        descriptor,
        &root.to_string_lossy(),
    ])
}

/// Identify the configured Codex profile independently of the App Server's
/// endpoint. A configured absolute root identifies the profile even before
/// the server creates it; attachment still verifies the root with the server.
pub(crate) fn agent_key(root: &Path) -> Option<String> {
    if !root.is_absolute()
        || root.parent().is_none()
        || root
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        return None;
    }
    let canonical = match root.canonicalize() {
        Ok(path) if path.is_dir() => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let ancestor = root.ancestors().find(|path| path.is_dir())?;
            ancestor
                .canonicalize()
                .ok()?
                .join(root.strip_prefix(ancestor).ok()?)
        }
        _ => return None,
    };
    Some(sha256_hex(&[
        "whalerein/codex/profile/v1",
        canonical.to_str()?,
    ]))
}

/// Endpoint fingerprint used to deduplicate discovery candidates.
pub(crate) fn endpoint_fingerprint(descriptor: &str) -> String {
    sha256_hex(&["whalerein/codex/endpoint/v1", descriptor])
}

/// Contents of the managed runtime provenance file. We write this ourselves at
/// launch, so a later reconnect can prove that the socket belongs to the data
/// root we enrolled and can distinguish a restart through a fresh nonce.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ManagedProvenance {
    pub registration: String,
    pub incarnation_nonce: String,
    pub pid: u32,
    pub socket: String,
    pub codex_home: String,
    pub created_at_unix_ms: i64,
}

pub(crate) fn managed_incarnation(registration: &str, nonce: &str) -> String {
    sha256_hex(&[INCARNATION_DOMAIN, registration, nonce])
}

/// Incarnation for an explicitly configured external endpoint. For a Unix
/// socket the socket inode/mtime is part of the evidence, so a server that
/// rebinds a new socket is a new incarnation. A TCP endpoint has no portable
/// process identity: the server's own user agent and reported home are used and
/// a restart is not distinguishable (recorded limitation).
pub(crate) fn external_incarnation(
    registration: &str,
    descriptor: &str,
    socket_identity: Option<&str>,
    user_agent: &str,
    codex_home: &str,
) -> String {
    sha256_hex(&[
        INCARNATION_DOMAIN,
        registration,
        descriptor,
        socket_identity.unwrap_or("no-socket-identity"),
        user_agent,
        codex_home,
    ])
}

pub(crate) fn new_nonce() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// `dev:ino:mtime_ns` for a Unix socket file, used as runtime evidence.
#[cfg(unix)]
pub(crate) fn socket_identity(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    Some(format!(
        "{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.mtime(),
        metadata.mtime_nsec()
    ))
}

#[cfg(not(unix))]
pub(crate) fn socket_identity(_path: &Path) -> Option<String> {
    None
}

pub(crate) fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn current_uid() -> u32 {
    unsafe { libc::geteuid() }
}

/// True when the path is owned by the current user and grants no group/other
/// access. A managed endpoint or data root that fails this check is ambiguous
/// ownership and must not be adopted.
#[cfg(unix)]
pub(crate) fn is_user_private(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    metadata.uid() == current_uid() && metadata.mode() & 0o077 == 0
}

#[cfg(not(unix))]
pub(crate) fn is_user_private(path: &Path) -> bool {
    std::fs::metadata(path).is_ok()
}

#[cfg(unix)]
pub(crate) fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    std::fs::create_dir_all(path)?;
    let metadata = std::fs::metadata(path)?;
    if !metadata.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "managed path is not a directory",
        ));
    }
    if metadata.uid() != current_uid() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "managed directory is owned by another user",
        ));
    }
    if metadata.mode() & 0o077 != 0 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

pub(crate) fn write_provenance(path: &Path, provenance: &ManagedProvenance) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(provenance)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&temporary, path)?;
    Ok(())
}

pub(crate) fn read_provenance(path: &Path) -> Option<ManagedProvenance> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(unix)]
pub(crate) fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(not(unix))]
pub(crate) fn process_alive(pid: u32) -> bool {
    pid != 0
}

pub(crate) fn managed_run_dir(data_root: &Path) -> PathBuf {
    data_root.join("run")
}

pub(crate) fn managed_socket_path(data_root: &Path) -> PathBuf {
    managed_run_dir(data_root).join("app-server.sock")
}

pub(crate) fn managed_provenance_path(data_root: &Path) -> PathBuf {
    managed_run_dir(data_root).join("instance.json")
}

pub(crate) fn managed_log_path(data_root: &Path) -> PathBuf {
    managed_run_dir(data_root).join("app-server.log")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_agent_key_is_stable_across_transport_reconnect_and_requires_profile_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let before_launch = agent_key(&profile).unwrap();
        assert_eq!(agent_key(Path::new("")), None);
        assert_eq!(agent_key(Path::new("ambiguous-relative-profile")), None);
        std::fs::create_dir(&profile).unwrap();
        assert_eq!(agent_key(&profile).as_deref(), Some(before_launch.as_str()));
        assert_ne!(agent_key(dir.path()), Some(before_launch));
    }

    #[test]
    fn registration_is_stable_for_the_same_root_and_endpoint() {
        let root = Path::new("/tmp/whalerein-codex-registration");
        let first = registration_key("unix:/tmp/sock", root);
        let second = registration_key("unix:/tmp/sock", root);
        assert_eq!(first, second);
        assert_ne!(first, registration_key("unix:/tmp/other", root));
        assert_eq!(first.len(), 64);
    }

    #[test]
    fn incarnation_changes_with_the_runtime_nonce() {
        let registration = registration_key("unix:/tmp/sock", Path::new("/tmp/root"));
        let first = managed_incarnation(&registration, "one");
        let second = managed_incarnation(&registration, "two");
        assert_ne!(first, second);
        assert_eq!(first, managed_incarnation(&registration, "one"));
    }

    #[test]
    fn external_incarnation_includes_socket_identity() {
        let registration = registration_key("unix:/tmp/sock", Path::new("/tmp/root"));
        let a = external_incarnation(
            &registration,
            "unix:/tmp/sock",
            Some("1:2:3:4"),
            "ua",
            "/home",
        );
        let b = external_incarnation(
            &registration,
            "unix:/tmp/sock",
            Some("9:9:9:9"),
            "ua",
            "/home",
        );
        assert_ne!(a, b);
    }

    #[test]
    fn provenance_round_trips() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("instance.json");
        let provenance = ManagedProvenance {
            registration: "r".into(),
            incarnation_nonce: "n".into(),
            pid: 42,
            socket: "s".into(),
            codex_home: "h".into(),
            created_at_unix_ms: 7,
        };
        write_provenance(&path, &provenance).unwrap();
        let read = read_provenance(&path).unwrap();
        assert_eq!(read.registration, "r");
        assert_eq!(read.pid, 42);
    }

    #[cfg(unix)]
    #[test]
    fn private_directory_enforcement_rejects_group_access() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("managed");
        ensure_private_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert!(is_user_private(&path));
    }

    #[test]
    fn nonce_is_fresh() {
        assert_ne!(new_nonce(), new_nonce());
    }

    #[test]
    fn clock_and_socket_identity_are_runtime_facts() {
        assert!(now_unix_ms() > 1_600_000_000_000);
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("socket");
        assert!(socket_identity(&file).is_none());
        std::fs::write(&file, b"x").unwrap();
        let identity = socket_identity(&file).unwrap();
        assert_eq!(identity.split(':').count(), 4);
    }

    #[test]
    fn process_liveness_uses_the_signal_zero_probe() {
        assert!(!process_alive(0));
        assert!(process_alive(std::process::id()));
        assert!(!process_alive(4_000_000));
    }

    #[cfg(unix)]
    #[test]
    fn user_private_checks_reject_missing_and_shared_paths() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        assert!(!is_user_private(&directory.path().join("missing")));
        let shared = directory.path().join("shared");
        std::fs::write(&shared, b"x").unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_user_private(&shared));
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(is_user_private(&shared));
    }

    #[cfg(unix)]
    #[test]
    fn private_directory_creation_rejects_regular_files() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("not-a-directory");
        std::fs::write(&file, b"x").unwrap();
        assert!(ensure_private_dir(&file).is_err());
    }

    #[test]
    fn provenance_helpers_tolerate_missing_and_corrupt_files() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing").join("instance.json");
        assert!(read_provenance(&missing).is_none());
        let provenance = ManagedProvenance {
            registration: "r".into(),
            incarnation_nonce: "n".into(),
            pid: 1,
            socket: "s".into(),
            codex_home: "h".into(),
            created_at_unix_ms: 1,
        };
        assert!(write_provenance(&missing, &provenance).is_err());
        let corrupt = directory.path().join("instance.json");
        std::fs::write(&corrupt, b"{not json").unwrap();
        assert!(read_provenance(&corrupt).is_none());
    }

    #[test]
    fn managed_paths_are_scoped_to_the_data_root() {
        let root = Path::new("/tmp/whalerein-managed-root");
        assert_eq!(managed_run_dir(root), root.join("run"));
        assert_eq!(
            managed_socket_path(root),
            root.join("run").join("app-server.sock")
        );
        assert_eq!(
            managed_provenance_path(root),
            root.join("run").join("instance.json")
        );
        assert_eq!(
            managed_log_path(root),
            root.join("run").join("app-server.log")
        );
    }

    #[test]
    fn external_incarnation_handles_missing_socket_identity() {
        let with_socket = external_incarnation("r", "unix:/a", Some("1:2:3:4"), "ua", "/home");
        let without_socket = external_incarnation("r", "unix:/a", None, "ua", "/home");
        assert_ne!(with_socket, without_socket);
        assert_eq!(
            without_socket,
            external_incarnation("r", "unix:/a", None, "ua", "/home")
        );
    }

    #[test]
    fn registration_uses_the_canonical_root() {
        let directory = tempfile::tempdir().unwrap();
        let canonical = directory.path().join("home");
        std::fs::create_dir(&canonical).unwrap();
        let indirect = directory.path().join("home").join("..").join("home");
        assert_eq!(
            registration_key("unix:/tmp/a", &canonical),
            registration_key("unix:/tmp/a", &indirect)
        );
        assert_eq!(endpoint_fingerprint("unix:/tmp/a").len(), 64);
        assert_ne!(
            endpoint_fingerprint("unix:/tmp/a"),
            endpoint_fingerprint("unix:/tmp/b")
        );
    }
}
