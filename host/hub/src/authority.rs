//! Service authority selection and per-authority namespacing.
//!
//! A Hub serves exactly one [`AuthorityId`] at a time. Every durable fact
//! (grants, checked instances, session aliases, approval aliases, journal rows
//! and store consent) is namespaced by that authority inside the operational
//! store. Switching authority therefore never reuses another authority's
//! checked set, aliases or receipts, and each authority also gets its own
//! private namespace directory below the Hub state root.
//!
//! Namespace directories are derived from a hash of the authority, never from
//! the authority text itself, so an authority value that contains a colon or a
//! slash cannot escape the state root.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use sha2::{Digest, Sha256};

use crate::error::{HubError, HubResult};
use crate::types::{AuthorityId, ServiceMode};

const NAMESPACE_DOMAIN: &str = "whalerein/hub/authority/v1";

/// Domain separator Access uses to derive a Standalone deployment authority id.
///
/// The value is part of the Standalone enrollment contract: Access derives
/// `sha256(prefix || "\n" || access_origin)` and returns it as `authorityId`.
/// The Hub re-derives it so an enrollment response cannot bind it to an address
/// the operator never named.
const STANDALONE_AUTHORITY_DOMAIN: &str = "whalerein/standalone-authority/v1";

/// The opaque authority id Access derives for one Standalone deployment origin.
pub fn standalone_authority_id(access_origin: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(STANDALONE_AUTHORITY_DOMAIN.as_bytes());
    hasher.update(b"\n");
    hasher.update(access_origin.as_bytes());
    hex::encode(hasher.finalize())
}

/// Whether an enrollment response's `authorityId` belongs to that origin.
///
/// Comparison is exact: the id is hexadecimal and case-sensitive, so a
/// case-folded or truncated value is rejected.
pub fn standalone_authority_matches(access_origin: &str, authority_id: &str) -> bool {
    authority_id == standalone_authority_id(access_origin)
}

/// A selected service authority and its mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorityBinding {
    pub authority: AuthorityId,
    pub mode: ServiceMode,
}

/// How an authority maps onto the local state directory.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthorityNamespace {
    pub directory: PathBuf,
}

impl std::fmt::Debug for AuthorityNamespace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorityNamespace").finish_non_exhaustive()
    }
}

/// Tracks the active authority binding for one Hub process.
///
/// The manager is intentionally free of persistence: [`crate::router::Hub`]
/// stores the binding through the operational store and re-activates it on
/// restart. This keeps namespace derivation and mode validation independent of
/// SQLite.
pub struct AuthorityManager {
    state_dir: PathBuf,
    current: RwLock<Option<AuthorityBinding>>,
    epoch: AtomicU64,
}

impl AuthorityManager {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
            current: RwLock::new(None),
            epoch: AtomicU64::new(0),
        }
    }

    fn read_current(&self) -> RwLockReadGuard<'_, Option<AuthorityBinding>> {
        self.current
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write_current(&self) -> RwLockWriteGuard<'_, Option<AuthorityBinding>> {
        self.current
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The binding in force, if the owner has configured a service.
    pub fn current(&self) -> Option<AuthorityBinding> {
        self.read_current().clone()
    }

    /// Monotonic counter bumped whenever the active authority changes.
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// Deterministic, opaque namespace directory for an authority.
    ///
    /// The path is stable across restarts and contains no authority text.
    pub fn namespace(&self, authority: &AuthorityId) -> AuthorityNamespace {
        let mut hasher = Sha256::new();
        hasher.update(NAMESPACE_DOMAIN.as_bytes());
        hasher.update([0u8]);
        hasher.update(authority.as_str().as_bytes());
        let digest = hasher.finalize();
        let encoded = hex::encode(&digest[..16]);
        AuthorityNamespace {
            directory: self.state_dir.join("authorities").join(encoded),
        }
    }

    /// Select an authority and mode, validating that the two agree.
    ///
    /// Returns the new binding. Selecting the same binding is idempotent and
    /// does not advance the epoch.
    pub fn activate(
        &self,
        authority: AuthorityId,
        mode: ServiceMode,
    ) -> HubResult<AuthorityBinding> {
        Self::validate_mode(&authority, mode)?;
        let namespace = self.namespace(&authority);
        std::fs::create_dir_all(&namespace.directory)?;
        set_private_directory(&namespace.directory);

        let next = AuthorityBinding { authority, mode };
        let mut guard = self.write_current();
        if guard.as_ref() != Some(&next) {
            self.epoch.fetch_add(1, Ordering::SeqCst);
            *guard = Some(next.clone());
        }
        Ok(next)
    }

    /// Fail unless a service authority is configured.
    pub fn require(&self) -> HubResult<AuthorityBinding> {
        self.current().ok_or(HubError::NoAuthority)
    }

    /// Validate the authority/mode pair without changing state.
    pub fn validate_mode(authority: &AuthorityId, mode: ServiceMode) -> HubResult<()> {
        let matches = match mode {
            ServiceMode::Cloud => authority.as_str().starts_with("cloud:"),
            ServiceMode::Standalone => authority.as_str().starts_with("standalone:"),
        };
        if matches {
            Ok(())
        } else {
            Err(HubError::AuthorityModeMismatch)
        }
    }

    /// Reset the in-process binding without persisting anything.
    ///
    /// Used by tests and by the Hub when it closes. It advances the epoch so
    /// in-flight publication fences observe a new generation.
    pub fn clear(&self) {
        let mut guard = self.write_current();
        if guard.take().is_some() {
            self.epoch.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[cfg(unix)]
fn set_private_directory(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn set_private_directory(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn authority(value: &str) -> AuthorityId {
        AuthorityId::parse(value).expect("valid authority")
    }

    #[test]
    fn namespace_is_stable_and_does_not_embed_authority_text() {
        let dir = tempfile::tempdir().expect("temp dir");
        let manager = AuthorityManager::new(dir.path());
        let cloud = manager.namespace(&authority("cloud:acct:workspace"));
        let again = manager.namespace(&authority("cloud:acct:workspace"));
        assert_eq!(cloud, again);
        let rendered = cloud.directory.to_string_lossy();
        assert!(!rendered.contains("acct"));
        assert!(!rendered.contains("workspace"));
        assert!(cloud.directory.starts_with(dir.path().join("authorities")));
    }

    #[test]
    fn standalone_authority_id_is_the_derived_origin_digest() {
        // Pinned against the Access implementation: sha256 of
        // "whalerein/standalone-authority/v1\nhttps://access.example.test".
        assert_eq!(
            standalone_authority_id("https://access.example.test"),
            "467f4e390c82b80be7a3846fe6fa72051858c6de17897fc8d04c74c481600539"
        );
        assert!(standalone_authority_matches(
            "https://access.example.test",
            "467f4e390c82b80be7a3846fe6fa72051858c6de17897fc8d04c74c481600539"
        ));
        // A different origin never shares the id, and the comparison is exact.
        assert_ne!(
            standalone_authority_id("http://192.168.1.20:8080"),
            standalone_authority_id("https://access.example.test")
        );
        assert!(!standalone_authority_matches(
            "https://access.example.test",
            "467F4E390C82B80BE7A3846FE6FA72051858C6DE17897FC8D04C74C481600539"
        ));
        assert!(!standalone_authority_matches(
            "https://access.example.test",
            ""
        ));
    }

    #[test]
    fn different_authorities_never_share_a_namespace() {
        let dir = tempfile::tempdir().expect("temp dir");
        let manager = AuthorityManager::new(dir.path());
        let cloud = manager.namespace(&authority("cloud:acct:one"));
        let other = manager.namespace(&authority("cloud:acct:two"));
        let standalone = manager.namespace(&authority("standalone:install"));
        assert_ne!(cloud.directory, other.directory);
        assert_ne!(cloud.directory, standalone.directory);
    }

    #[test]
    fn activation_requires_matching_mode_and_bumps_epoch_on_switch() {
        let dir = tempfile::tempdir().expect("temp dir");
        let manager = AuthorityManager::new(dir.path());
        assert!(manager.require().is_err());
        let binding = manager
            .activate(authority("cloud:acct:ws"), ServiceMode::Cloud)
            .expect("activate cloud");
        assert_eq!(binding.mode, ServiceMode::Cloud);
        let epoch = manager.epoch();
        manager
            .activate(authority("cloud:acct:ws"), ServiceMode::Cloud)
            .expect("idempotent");
        assert_eq!(manager.epoch(), epoch);
        manager
            .activate(authority("standalone:local"), ServiceMode::Standalone)
            .expect("activate standalone");
        assert!(manager.epoch() > epoch);
        assert!(manager
            .activate(authority("cloud:acct:ws"), ServiceMode::Standalone)
            .is_err());
    }

    #[test]
    fn clearing_forgets_the_binding() {
        let dir = tempfile::tempdir().expect("temp dir");
        let manager = AuthorityManager::new(dir.path());
        manager
            .activate(authority("cloud:acct:ws"), ServiceMode::Cloud)
            .expect("activate");
        manager.clear();
        assert!(manager.current().is_none());
    }

    #[test]
    fn namespace_debug_is_redacted() {
        let dir = tempfile::tempdir().expect("temp dir");
        let manager = AuthorityManager::new(dir.path());
        let namespace = manager.namespace(&authority("cloud:acct:ws"));
        assert!(!format!("{namespace:?}").contains("authorities"));
        assert!(!namespace.directory.to_string_lossy().contains("acct"));
    }
}
