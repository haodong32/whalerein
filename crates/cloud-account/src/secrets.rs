//! The secret-storage boundary and its implementations.
//!
//! Private keys, device transport tokens and cache keys only ever pass through
//! this trait. They never enter configuration files, logs or SQLite. The
//! implementations live here so Core, the desktop app and future clients share
//! one storage contract instead of each growing its own keychain handling.

use std::collections::HashMap;
use std::sync::Mutex;

#[cfg(all(feature = "keyring", windows))]
mod windows;

/// Secret storage boundary. This is the only externally injected capability.
pub trait SecretStore: Send + Sync {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, SecretError>;
    fn save(&self, key: &str, value: &[u8]) -> Result<(), SecretError>;
    fn delete(&self, key: &str) -> Result<(), SecretError>;
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SecretError {
    #[error("secret backend unavailable")]
    Unavailable,
    #[error("secret operation failed")]
    Failed,
}

/// Process-local secret store used by tests and by headless test harnesses.
///
/// It is intentionally not selected by default: production builds use the OS
/// keyring. Selecting this store makes secrets disappear when the process exits.
#[derive(Debug, Default)]
pub struct MemorySecretStore {
    values: Mutex<HashMap<String, Vec<u8>>>,
}

impl MemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of stored entries for isolated secret-lifecycle checks.
    pub fn len(&self) -> usize {
        self.values.lock().expect("secret store mutex").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl SecretStore for MemorySecretStore {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, SecretError> {
        Ok(self
            .values
            .lock()
            .expect("secret store mutex")
            .get(key)
            .cloned())
    }

    fn save(&self, key: &str, value: &[u8]) -> Result<(), SecretError> {
        self.values
            .lock()
            .expect("secret store mutex")
            .insert(key.to_owned(), value.to_vec());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), SecretError> {
        self.values.lock().expect("secret store mutex").remove(key);
        Ok(())
    }
}

/// Explicit local alternative to the OS keyring on Unix.
/// Secrets are stored unencrypted under a private directory.
#[cfg(any(unix, test))]
#[derive(Debug, Clone)]
pub struct FileSecretStore {
    directory: std::path::PathBuf,
}

#[cfg(any(unix, test))]
impl FileSecretStore {
    pub fn new(directory: impl Into<std::path::PathBuf>) -> Self {
        // Normalize the path lexically so a trailing separator or `.` segment
        // cannot make `symlink_metadata` follow a final symlink. Without this,
        // `link/` is accepted while `link` is rejected, writing secrets through
        // the symlink target.
        let directory = directory.into().components().collect();
        Self { directory }
    }

    fn path(&self, key: &str) -> std::path::PathBuf {
        self.directory.join(sha256_hex(key.as_bytes()))
    }

    fn directory_exists(&self) -> Result<bool, SecretError> {
        match std::fs::symlink_metadata(&self.directory) {
            Ok(metadata) if metadata.is_dir() && is_private(&metadata) => Ok(true),
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && self.missing_parent_is_valid() =>
            {
                Ok(false)
            }
            _ => Err(SecretError::Failed),
        }
    }

    fn missing_parent_is_valid(&self) -> bool {
        // Windows may report PATH_NOT_FOUND when an ancestor is a file, while
        // Unix reports ENOTDIR. Only a genuinely missing directory is empty.
        for ancestor in self.directory.ancestors() {
            let ancestor = if ancestor.as_os_str().is_empty() {
                std::path::Path::new(".")
            } else {
                ancestor
            };
            match std::fs::metadata(ancestor) {
                Ok(metadata) => return metadata.is_dir(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return false,
            }
        }
        false
    }
}

#[cfg(unix)]
fn is_private(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions.
    metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0
}

#[cfg(all(not(unix), test))]
fn is_private(_metadata: &std::fs::Metadata) -> bool {
    true
}

#[cfg(any(unix, test))]
impl SecretStore for FileSecretStore {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, SecretError> {
        use std::io::{ErrorKind, Read};

        if !self.directory_exists()? {
            return Ok(None);
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let mut file = match options.open(self.path(key)) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(SecretError::Failed),
        };
        let metadata = file.metadata().map_err(|_| SecretError::Failed)?;
        if !metadata.is_file() || !is_private(&metadata) {
            return Err(SecretError::Failed);
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|_| SecretError::Failed)?;
        Ok(Some(bytes))
    }

    fn save(&self, key: &str, value: &[u8]) -> Result<(), SecretError> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&self.directory)
            .map_err(|_| SecretError::Unavailable)?;
        if !self.directory_exists()? {
            return Err(SecretError::Unavailable);
        }
        write_atomically(&self.path(key), value)
    }

    fn delete(&self, key: &str) -> Result<(), SecretError> {
        if !self.directory_exists()? {
            return Ok(());
        }
        match std::fs::remove_file(self.path(key)) {
            Ok(()) => {
                #[cfg(unix)]
                std::fs::File::open(&self.directory)
                    .and_then(|directory| directory.sync_all())
                    .map_err(|_| SecretError::Failed)?;
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(SecretError::Failed),
        }
    }
}

/// OS-protected secret storage. Compiled in with the `keyring` feature.
#[cfg(feature = "keyring")]
#[derive(Debug, Clone)]
pub struct KeyringSecretStore {
    service: String,
    #[cfg(all(windows, test))]
    directory: Option<std::path::PathBuf>,
}

#[cfg(feature = "keyring")]
impl KeyringSecretStore {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            #[cfg(all(windows, test))]
            directory: None,
        }
    }

    fn entry(&self, key: &str) -> Result<keyring::Entry, SecretError> {
        keyring::Entry::new(&self.service, key).map_err(map_keyring_error)
    }
}

#[cfg(feature = "keyring")]
fn map_keyring_error(error: keyring::Error) -> SecretError {
    match error {
        keyring::Error::NoEntry
        | keyring::Error::NoStorageAccess(_)
        | keyring::Error::PlatformFailure(_) => SecretError::Unavailable,
        _ => SecretError::Failed,
    }
}

#[cfg(feature = "keyring")]
impl SecretStore for KeyringSecretStore {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, SecretError> {
        #[cfg(windows)]
        if let Some(value) = windows::load(self, key)? {
            return Ok(Some(value));
        }
        match self.entry(key)?.get_secret() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(map_keyring_error(error)),
        }
    }

    fn save(&self, key: &str, value: &[u8]) -> Result<(), SecretError> {
        #[cfg(windows)]
        {
            windows::save(self, key, value)
        }
        #[cfg(not(windows))]
        self.entry(key)?
            .set_secret(value)
            .map_err(map_keyring_error)
    }

    fn delete(&self, key: &str) -> Result<(), SecretError> {
        match self.entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(error) => return Err(map_keyring_error(error)),
        }
        #[cfg(windows)]
        windows::delete(self, key)?;
        Ok(())
    }
}

/// Secret key names. They contain the opaque device id, never secret material.
pub mod keys {
    pub fn pairing_history(device_id: &str) -> String {
        format!("whalerein:v1:pairing-history:{device_id}")
    }
    pub fn pending_pairing(device_id: &str) -> String {
        format!("whalerein:pq-v1:pending-pairing:{device_id}")
    }
    /// Persisted new key and operation for an in-flight client-key rotation.
    pub fn pending_rotation(device_id: &str) -> String {
        format!("whalerein:v1:pending-rotation:{device_id}")
    }
    pub fn device_private_key(device_id: &str) -> String {
        format!("whalerein:pq-v1:identity-seed:{device_id}")
    }

    pub fn device_token(device_id: &str) -> String {
        format!("whalerein:v1:device-token:{device_id}")
    }

    pub fn cache_key(device_id: &str) -> String {
        format!("whalerein:v1:cache-key:{device_id}")
    }

    pub fn diagnostic_salt(device_id: &str) -> String {
        format!("whalerein:v1:diagnostic-salt:{device_id}")
    }
}

/// The helpers below are shared by the two encrypted file backends: the Unix
/// file store (`unix`, always built for tests) and the Windows DPAPI slot
/// (`keyring` + `windows`). A target that builds neither would see them as
/// dead code under `clippy -D warnings`, so gate them to their real users.
#[cfg(any(unix, test, all(feature = "keyring", windows)))]
fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(data).into()
}

#[cfg(any(unix, test, all(feature = "keyring", windows)))]
fn sha256_hex(data: &[u8]) -> String {
    let digest = sha256_bytes(data);
    let mut encoded = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

/// Durable atomic replace: temp in the same directory, fsync file, rename,
/// fsync directory. A failure never removes the previous complete document.
#[cfg(any(unix, test, all(feature = "keyring", windows)))]
fn write_atomically(path: &std::path::Path, bytes: &[u8]) -> Result<(), SecretError> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    let parent = path.parent().ok_or(SecretError::Failed)?;
    std::fs::create_dir_all(parent).map_err(|_| SecretError::Failed)?;
    let name = path.file_name().ok_or(SecretError::Failed)?;
    let temporary = parent.join(format!(
        ".{}.tmp-{}-{}",
        name.to_string_lossy(),
        std::process::id(),
        TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary).map_err(|_| SecretError::Failed)?;
    let result = (|| {
        file.write_all(bytes).map_err(|_| SecretError::Failed)?;
        file.sync_all().map_err(|_| SecretError::Failed)?;
        drop(file);
        std::fs::rename(&temporary, path).map_err(|_| SecretError::Failed)?;
        #[cfg(unix)]
        {
            let directory = std::fs::File::open(parent).map_err(|_| SecretError::Failed)?;
            directory.sync_all().map_err(|_| SecretError::Failed)?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn secret_store_implements_object_safe_send_sync_contract() {
        assert_send_sync::<MemorySecretStore>();
        let store: Box<dyn SecretStore> = Box::new(MemorySecretStore::new());
        assert!(store.load("missing").unwrap().is_none());
    }

    #[test]
    fn loads_saved_memory_secret_and_deletes_it() {
        let store = MemorySecretStore::new();
        store.save("a", b"value").unwrap();
        assert_eq!(store.load("a").unwrap().as_deref(), Some(&b"value"[..]));
        assert_eq!(store.len(), 1);
        store.delete("a").unwrap();
        assert!(store.load("a").unwrap().is_none());
        assert!(store.is_empty());
        store.delete("a").unwrap();
    }

    #[test]
    fn loads_saved_file_secret_with_private_permissions_then_deletes_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSecretStore::new(dir.path().join("secrets"));
        assert!(store.load("k").unwrap().is_none());
        store.save("k", b"value").unwrap();
        assert_eq!(store.load("k").unwrap().as_deref(), Some(&b"value"[..]));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = store.path("k");
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        store.delete("k").unwrap();
        store.delete("k").unwrap();
        assert!(store.load("k").unwrap().is_none());
    }

    #[test]
    fn reports_file_secret_save_and_load_failures() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let store = FileSecretStore::new(blocker.join("secrets"));
        assert!(matches!(
            store.save("k", b"v"),
            Err(SecretError::Unavailable)
        ));
        assert!(matches!(store.load("k"), Err(SecretError::Failed)));
        assert!(matches!(store.delete("k"), Err(SecretError::Failed)));
        let missing = FileSecretStore::new(dir.path().join("missing/child"));
        assert!(missing.load("k").unwrap().is_none());
        missing.delete("k").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_trailing_separator_or_dot_cannot_turn_a_symlinked_directory_into_a_store() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let temp = tempfile::tempdir().unwrap();
        let private = temp.path().join("private");
        std::fs::create_dir(&private).unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = temp.path().join("link");
        symlink(&private, &link).unwrap();

        for spelling in [
            format!("{}/", link.display()),
            format!("{}/.", link.display()),
            format!("{}//", link.display()),
        ] {
            let store = FileSecretStore::new(&spelling);
            assert!(
                store.save("key", b"fixture").is_err(),
                "wrote a secret through a symlinked directory using {spelling:?}"
            );
            assert!(
                store.load("key").is_err(),
                "read a secret through a symlinked directory using {spelling:?}"
            );
        }
        assert_eq!(
            std::fs::read_dir(&private).unwrap().count(),
            0,
            "a rejected store must not create files in the symlink target"
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_secret_store_rejects_shared_directories_and_symlinked_secrets() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("secrets");
        let store = FileSecretStore::new(&directory);
        store.save("key", b"fixture").unwrap();
        let path = store.path("key");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(store.load("key"), Err(SecretError::Failed));
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(store.delete("key"), Err(SecretError::Failed));
        assert_eq!(store.save("other", b"fixture"), Err(SecretError::Failed));
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();

        let outside = temp.path().join("outside");
        std::fs::write(&outside, b"outside").unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600)).unwrap();
        store.delete("key").unwrap();
        symlink(&outside, &path).unwrap();
        assert_eq!(store.load("key"), Err(SecretError::Failed));
        store.save("key", b"replacement").unwrap();
        assert_eq!(
            store.load("key").unwrap().as_deref(),
            Some(&b"replacement"[..])
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
    }

    #[test]
    fn an_empty_directory_path_is_not_a_usable_store() {
        let store = FileSecretStore::new("");
        // Nothing exists yet, so reading reports absence without creating it.
        assert_eq!(store.load("key").unwrap(), None);
        assert_eq!(store.save("key", b"value"), Err(SecretError::Unavailable));
        store.delete("key").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn file_secret_store_fails_closed_when_directory_permissions_deny_access() {
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() } == 0 {
            // Root bypasses directory permissions; the non-root job runs this.
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("secrets");
        let store = FileSecretStore::new(&directory);
        store.save("key", b"fixture").unwrap();

        // Write+execute but no read: the unlink succeeds, so the durability
        // sync that re-opens the directory is what must fail.
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o300)).unwrap();
        assert_eq!(store.delete("key"), Err(SecretError::Failed));
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(store.load("key").unwrap(), None);

        store.save("key", b"fixture").unwrap();
        // Read+execute but no write: the unlink itself fails.
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500)).unwrap();
        assert_eq!(store.delete("key"), Err(SecretError::Failed));
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(store.load("key").unwrap().as_deref(), Some(&b"fixture"[..]));
    }

    #[test]
    fn a_failed_atomic_replace_removes_its_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSecretStore::new(dir.path().join("secrets"));
        // Seed the store so the directory is created with its private mode.
        store.save("other", b"seed").unwrap();
        // A directory at the destination makes the final rename fail after the
        // temporary document was written.
        std::fs::create_dir_all(store.path("key")).unwrap();
        assert_eq!(store.save("key", b"value"), Err(SecretError::Failed));
        let entries: Vec<String> = std::fs::read_dir(dir.path().join("secrets"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        // The seeded secret and the destination directory remain; no temp file
        // from the failed replace leaks into the store.
        assert_eq!(entries.len(), 2);
        assert!(entries.contains(&sha256_hex(b"key")));
        assert!(entries.contains(&sha256_hex(b"other")));
    }

    #[test]
    fn secret_key_names_are_derived_from_device_id() {
        assert_eq!(
            keys::device_private_key("dev"),
            "whalerein:pq-v1:identity-seed:dev"
        );
        assert_eq!(keys::device_token("dev"), "whalerein:v1:device-token:dev");
        assert_eq!(keys::cache_key("dev"), "whalerein:v1:cache-key:dev");
        assert_eq!(
            keys::pairing_history("dev"),
            "whalerein:v1:pairing-history:dev"
        );
        assert_eq!(
            keys::pending_pairing("dev"),
            "whalerein:pq-v1:pending-pairing:dev"
        );
        assert_eq!(
            keys::pending_rotation("dev"),
            "whalerein:v1:pending-rotation:dev"
        );
        assert!(keys::diagnostic_salt("dev").contains("diagnostic-salt"));
    }

    #[cfg(feature = "keyring")]
    #[test]
    fn map_keyring_error_classifies_no_storage_access_as_unavailable() {
        let err = keyring::Error::NoStorageAccess(Box::new(std::io::Error::other("locked")));
        assert_eq!(map_keyring_error(err), SecretError::Unavailable);
        assert_eq!(
            map_keyring_error(keyring::Error::NoEntry),
            SecretError::Unavailable
        );
        assert_eq!(
            map_keyring_error(keyring::Error::PlatformFailure(Box::new(
                std::io::Error::other("platform")
            ))),
            SecretError::Unavailable
        );
        assert_eq!(
            map_keyring_error(keyring::Error::TooLong("key".into(), 64)),
            SecretError::Failed
        );
    }
}

#[cfg(all(test, feature = "keyring", target_os = "macos"))]
mod keyring_manual {
    use super::*;

    #[test]
    #[ignore = "touches the macOS login keychain; run explicitly for SecretStore verification"]
    fn stores_loads_and_deletes_binary_secrets_in_macos_keychain() {
        let service = format!("whalerein-test-{}", std::process::id());
        let store = KeyringSecretStore::new(&service);
        let key = "roundtrip";
        assert_eq!(store.load(key).unwrap(), None);
        store.save(key, b"binary\x00secret").unwrap();
        assert_eq!(store.load(key).unwrap(), Some(b"binary\x00secret".to_vec()));
        store.delete(key).unwrap();
        assert!(matches!(
            store.load(key),
            Err(SecretError::Unavailable) | Ok(None)
        ));
    }
}
