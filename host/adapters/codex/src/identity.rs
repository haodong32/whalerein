//! Registration, incarnation and endpoint identity.
//!
//! A durable registration binds a product to a proven Codex home and endpoint
//! fingerprint. An incarnation is a separate, fresh runtime fact: every lazy
//! App Server launch is a new incarnation. Public identifiers never contain
//! these values; they stay adapter-private.

use std::path::{Path, PathBuf};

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
pub(crate) fn registration_key(descriptor: &str, codex_home: &Path) -> String {
    // Use the same ancestor-based normalization as `agent_key`: a profile that
    // does not exist yet (first login pending) must keep one registration, and
    // macOS `/var` -> `/private/var` canonicalization must not change it once
    // `codex login` creates the directory.
    let root = normalized_profile_path(codex_home).unwrap_or_else(|| codex_home.to_path_buf());
    sha256_hex(&[
        REGISTRATION_DOMAIN,
        PRODUCT_KEY,
        descriptor,
        &root.to_string_lossy(),
    ])
}

/// Identify the configured Codex profile independently of the App Server
/// endpoint.
///
/// The home directory may not exist yet: a user can install Codex without ever
/// signing in, and the Hub must still show one stable profile row instead of an
/// unstable identity. A missing tail is resolved against its nearest existing
/// ancestor, so the key survives the first `codex login` creating the directory.
pub(crate) fn agent_key(root: &Path) -> Option<String> {
    let canonical = normalized_profile_path(root)?;
    Some(sha256_hex(&[
        "whalerein/codex/profile/v1",
        canonical.to_str()?,
    ]))
}

/// Canonical form of a profile home that may not exist yet.
///
/// A missing tail is resolved against its nearest existing ancestor, so the
/// key survives the first `codex login` creating the directory and macOS
/// `/var` vs `/private/var` canonicalization. A relative path, a parent
/// traversal or a non-directory target is not a usable profile.
fn normalized_profile_path(root: &Path) -> Option<PathBuf> {
    if !root.is_absolute() || root.parent().is_none() {
        return None;
    }
    match root.canonicalize() {
        Ok(path) if path.is_dir() => Some(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A missing tail is resolved against its nearest existing ancestor,
            // but an unresolved `..` would make the lexical result ambiguous.
            if root
                .components()
                .any(|part| part == std::path::Component::ParentDir)
            {
                return None;
            }
            let ancestor = root.ancestors().find(|path| path.is_dir())?;
            Some(
                ancestor
                    .canonicalize()
                    .ok()?
                    .join(root.strip_prefix(ancestor).ok()?),
            )
        }
        _ => None,
    }
}

/// Endpoint fingerprint used to deduplicate discovery candidates.
pub(crate) fn endpoint_fingerprint(descriptor: &str) -> String {
    sha256_hex(&["whalerein/codex/endpoint/v1", descriptor])
}

/// Fresh incarnation for a lazy stdio App Server. The nonce makes every launch
/// distinguishable, so the Hub treats a restarted child as a new runtime.
pub(crate) fn local_incarnation(registration: &str, nonce: &str) -> String {
    sha256_hex(&[INCARNATION_DOMAIN, registration, nonce])
}

/// Incarnation for an explicitly configured external endpoint. For a Unix
/// socket the socket inode/mtime is part of the evidence, so a server that
/// rebinds a new socket is a new incarnation. A TCP endpoint has no portable
/// process identity: the server's own user agent and reported home are used and
/// a restart is not distinguishable (recorded limitation). An external stdio
/// child uses [`local_incarnation`] because this adapter owns its fresh process.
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
/// access. An external endpoint that fails this check is ambiguous ownership
/// and must not be adopted.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_agent_key_is_stable_across_first_login_and_requires_profile_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let before_login = agent_key(&profile).unwrap();
        let registration_before_login = registration_key("local-stdio", &profile);
        assert_eq!(agent_key(Path::new("")), None);
        assert_eq!(agent_key(Path::new("ambiguous-relative-profile")), None);
        std::fs::create_dir(&profile).unwrap();
        assert_eq!(
            agent_key(&profile).as_deref(),
            Some(before_login.as_str()),
            "creating ~/.codex on first login must not change the profile identity"
        );
        assert_eq!(
            registration_key("local-stdio", &profile),
            registration_before_login,
            "creating ~/.codex on first login must not change the endpoint registration"
        );
        assert_ne!(agent_key(dir.path()), Some(before_login));
    }

    #[test]
    fn registration_is_stable_for_the_same_root_and_endpoint() {
        let root = Path::new("/tmp/whalerein-codex-registration");
        let first = registration_key("local-stdio", root);
        let second = registration_key("local-stdio", root);
        assert_eq!(first, second);
        assert_ne!(first, registration_key("unix:/tmp/other", root));
        assert_eq!(first.len(), 64);
    }

    #[test]
    fn incarnation_changes_with_the_runtime_nonce() {
        let registration = registration_key("local-stdio", Path::new("/tmp/root"));
        let first = local_incarnation(&registration, "one");
        let second = local_incarnation(&registration, "two");
        assert_ne!(first, second);
        assert_eq!(first, local_incarnation(&registration, "one"));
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
