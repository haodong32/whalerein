//! Current-user DPAPI storage for Windows secrets. Credential Manager limits
//! each value to 2,560 bytes, below the size of a pending hybrid pairing.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};
use zeroize::Zeroize;

use super::{KeyringSecretStore, SecretError};

struct Slot {
    path: PathBuf,
    entropy: [u8; 32],
}

impl Slot {
    fn for_key(store: &KeyringSecretStore, key: &str) -> Result<Self, SecretError> {
        #[cfg(test)]
        let directory = store
            .directory
            .clone()
            .map(Ok)
            .unwrap_or_else(user_directory)?;
        #[cfg(not(test))]
        let directory = user_directory()?;
        let namespace = crate::util::sha256_hex(store.service.as_bytes());
        let name = crate::util::sha256_hex(key.as_bytes());
        let entropy = crate::util::sha256(
            format!("whalerein/windows-secrets/v1/{namespace}/{name}").as_bytes(),
        );
        Ok(Self {
            path: directory.join(namespace).join(name),
            entropy,
        })
    }
}

fn user_directory() -> Result<PathBuf, SecretError> {
    let base = directories::BaseDirs::new().ok_or(SecretError::Unavailable)?;
    Ok(base.data_local_dir().join("whalerein").join("secrets"))
}

fn blob(bytes: &[u8]) -> Result<CRYPT_INTEGER_BLOB, SecretError> {
    Ok(CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len()).map_err(|_| SecretError::Failed)?,
        pbData: bytes.as_ptr().cast_mut(),
    })
}

fn crypt(bytes: &[u8], entropy: &[u8], protect: bool) -> Result<Vec<u8>, SecretError> {
    let input = blob(bytes)?;
    let entropy = blob(entropy)?;
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    // SAFETY: The input and entropy buffers live through the call and are read
    // only by DPAPI. Output is a caller-owned structure. Optional pointers are
    // null and UI prompts are disabled for noninteractive clients.
    let success = unsafe {
        if protect {
            CryptProtectData(
                &input,
                null(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if success == 0 {
        return Err(SecretError::Failed);
    }
    if output.pbData.is_null() {
        return if output.cbData == 0 {
            Ok(Vec::new())
        } else {
            Err(SecretError::Failed)
        };
    }
    // SAFETY: A successful call returns a DPAPI allocation containing cbData
    // bytes. Copy it before releasing it with the required Windows allocator.
    let data = unsafe { std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize) };
    let copy = data.to_vec();
    if !protect {
        data.zeroize();
    }
    // SAFETY: DPAPI allocated this buffer and it has not been freed.
    unsafe { LocalFree(output.pbData.cast()) };
    Ok(copy)
}

pub(super) fn load(store: &KeyringSecretStore, key: &str) -> Result<Option<Vec<u8>>, SecretError> {
    let slot = Slot::for_key(store, key)?;
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&slot.path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(SecretError::Failed),
    };
    let metadata = file.metadata().map_err(|_| SecretError::Failed)?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(SecretError::Failed);
    }
    let mut ciphertext = Vec::new();
    file.read_to_end(&mut ciphertext)
        .map_err(|_| SecretError::Failed)?;
    Ok(Some(crypt(&ciphertext, &slot.entropy, false)?))
}

pub(super) fn save(store: &KeyringSecretStore, key: &str, value: &[u8]) -> Result<(), SecretError> {
    let slot = Slot::for_key(store, key)?;
    let ciphertext = crypt(value, &slot.entropy, true)?;
    crate::configuration::writer::write_atomically(&slot.path, &ciphertext)
        .map_err(|_| SecretError::Failed)
}

pub(super) fn delete(store: &KeyringSecretStore, key: &str) -> Result<(), SecretError> {
    let slot = Slot::for_key(store, key)?;
    match fs::remove_file(&slot.path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(_) => Err(SecretError::Failed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::secrets::SecretStore;

    #[test]
    fn windows_secrets_round_trip_pairing_sized_values_and_bind_slots() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = KeyringSecretStore::new("whalerein-dpapi-test");
        store.directory = Some(directory.path().to_owned());
        let value = vec![7; 8 * 1024];
        assert_eq!(store.load("pending").unwrap(), None);
        store.save("pending", &value).unwrap();
        assert_eq!(store.clone().load("pending").unwrap(), Some(value.clone()));

        let original = Slot::for_key(&store, "pending").unwrap();
        let other = Slot::for_key(&store, "other").unwrap();
        let ciphertext = fs::read(&original.path).unwrap();
        assert_ne!(ciphertext, value);
        fs::copy(&original.path, &other.path).unwrap();
        assert_eq!(store.load("other"), Err(SecretError::Failed));
        store.save("pending", b"new value").unwrap();
        assert_eq!(
            store.load("pending").unwrap().as_deref(),
            Some(&b"new value"[..])
        );
        store.delete("pending").unwrap();
        assert_eq!(store.load("pending").unwrap(), None);
    }

    #[test]
    fn windows_secrets_read_and_remove_legacy_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = KeyringSecretStore::new(format!(
            "whalerein-dpapi-test-{}",
            crate::util::random_id(12)
        ));
        store.directory = Some(directory.path().to_owned());
        let legacy = store.entry("legacy").unwrap();
        legacy.set_secret(b"fixture credential").unwrap();
        assert_eq!(
            store.load("legacy").unwrap().as_deref(),
            Some(&b"fixture credential"[..])
        );

        store.save("legacy", b"updated fixture").unwrap();
        assert_eq!(
            store.load("legacy").unwrap().as_deref(),
            Some(&b"updated fixture"[..])
        );
        store.delete("legacy").unwrap();
        assert_eq!(store.load("legacy").unwrap(), None);
        assert!(matches!(legacy.get_secret(), Err(keyring::Error::NoEntry)));
    }
}
