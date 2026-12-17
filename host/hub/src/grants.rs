//! Host-owned device grants.
//!
//! Grants are the Host's own authorization record. Cloud mode admits a device
//! that signed in to the same account and workspace automatically (or reuses
//! its existing grant) without a QR scan or separate approval. Standalone mode
//! requires an explicit owner approval of an Access-issued pairing claim.
//!
//! The store keeps a public-key reference only. A grant is bound to one
//! authority, and every lookup is authority-scoped, so a device authorized in
//! one workspace cannot be recognized in another. Revocation is durable;
//! signing in again does not restore a revoked installation. A grant whose
//! public key is missing or different produces a typed recovery error instead
//! of a silent re-admission.

use std::fmt;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::authority::AuthorityBinding;
use crate::error::{HubError, HubResult};
use crate::store::{GrantRow, Store};
use crate::types::{DeviceId, Rights, ServiceMode};
use crate::util::{now_unix_ms, random_hex};

const KEY_DOMAIN: &str = "whalerein/fingerprint/v1";

/// A digest of a device public key. Private key material never enters the Hub.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PublicKeyRef([u8; 32]);

impl PublicKeyRef {
    /// Derive the reference from an encoded public key.
    pub fn from_public_key(public_key: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(KEY_DOMAIN.as_bytes());
        hasher.update(public_key);
        Self(hasher.finalize().into())
    }

    /// Parse a stored reference digest.
    pub fn from_hex(value: &str) -> HubResult<Self> {
        let bytes = hex::decode(value)
            .map_err(|_| HubError::InvalidRequest("public key reference is not hex".into()))?;
        let bytes: [u8; 32] = bytes.try_into().map_err(|_| {
            HubError::InvalidRequest("public key reference has the wrong length".into())
        })?;
        Ok(Self(bytes))
    }

    pub fn as_hex(&self) -> String {
        hex::encode(self.0)
    }
}

impl fmt::Debug for PublicKeyRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // A public key reference is not secret, but a truncated rendering keeps
        // diagnostics free of full device fingerprints.
        f.debug_tuple("PublicKeyRef")
            .field(&hex::encode(&self.0[..8]))
            .finish()
    }
}

/// An active or revoked device grant.
#[derive(Clone)]
pub struct Grant {
    pub grant_id: String,
    pub device: DeviceId,
    pub mode: ServiceMode,
    pub rights: Rights,
    pub public_key: PublicKeyRef,
    pub revoked: bool,
}

impl fmt::Debug for Grant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Grant")
            .field("grant_id", &self.grant_id)
            .field("mode", &self.mode)
            .field("rights", &self.rights)
            .field("revoked", &self.revoked)
            .finish_non_exhaustive()
    }
}

/// Host-owned grant service.
pub struct Grants {
    store: Arc<Store>,
}

impl fmt::Debug for Grants {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Grants").finish_non_exhaustive()
    }
}

impl Grants {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }

    /// Admit or re-admit an eligible signed-in Cloud device.
    ///
    /// The same device and key reuse the stored grant with intersected rights.
    /// A different key yields [`HubError::RecoveryRequired`]; a revoked grant
    /// yields [`HubError::Revoked`].
    pub fn admit_cloud(
        &self,
        binding: &AuthorityBinding,
        device: &DeviceId,
        key: PublicKeyRef,
        rights: Rights,
    ) -> HubResult<Grant> {
        if binding.mode != ServiceMode::Cloud {
            return Err(HubError::PairingRequired);
        }
        let authority = binding.authority.as_str();
        let public_key = key.as_hex();
        if let Some(existing) = self
            .store
            .active_grant_for_device(authority, device.as_str())?
        {
            if existing.public_key != public_key {
                return Err(HubError::RecoveryRequired);
            }
            let effective = existing.rights.intersect(rights);
            self.store
                .update_grant_rights(authority, &existing.grant_id, effective)?;
            return grant_from_row(existing, effective);
        }
        if self
            .store
            .latest_grant_for_device(authority, device.as_str())?
            .is_some()
        {
            // A revoked installation is not restored by signing in again.
            return Err(HubError::Revoked);
        }
        let grant = GrantRow {
            grant_id: random_hex(16),
            device_id: device.as_str().to_string(),
            mode: binding.mode,
            public_key,
            rights,
            revoked_at: None,
            created_at: now_unix_ms(),
        };
        self.store.insert_grant(authority, &grant)?;
        grant_from_row(grant, rights)
    }

    /// Admit one device that Access authorized through a pairing claim.
    ///
    /// The invitation is consumed by Access; the Host creates its own grant
    /// for the exact Noise key proved by the pairing handshake.
    pub fn admit_paired(
        &self,
        binding: &AuthorityBinding,
        device: &DeviceId,
        key: PublicKeyRef,
        rights: Rights,
    ) -> HubResult<Grant> {
        let authority = binding.authority.as_str();
        let public_key = key.as_hex();
        if let Some(existing) = self
            .store
            .active_grant_for_device(authority, device.as_str())?
        {
            if existing.public_key != public_key {
                return Err(HubError::RecoveryRequired);
            }
            let effective = existing.rights.intersect(rights);
            self.store
                .update_grant_rights(authority, &existing.grant_id, effective)?;
            return grant_from_row(existing, effective);
        }
        let grant = GrantRow {
            grant_id: random_hex(16),
            device_id: device.as_str().to_string(),
            mode: binding.mode,
            public_key,
            rights,
            revoked_at: None,
            created_at: now_unix_ms(),
        };
        self.store.insert_grant(authority, &grant)?;
        grant_from_row(grant, rights)
    }

    /// Resume the stored grant for a restarting device after proving its key.
    pub fn resume(
        &self,
        binding: &AuthorityBinding,
        device: &DeviceId,
        key: PublicKeyRef,
    ) -> HubResult<Grant> {
        let authority = binding.authority.as_str();
        if let Some(existing) = self
            .store
            .active_grant_for_device(authority, device.as_str())?
        {
            if existing.public_key != key.as_hex() {
                return Err(HubError::RecoveryRequired);
            }
            let rights = existing.rights;
            return grant_from_row(existing, rights);
        }
        if self
            .store
            .latest_grant_for_device(authority, device.as_str())?
            .is_some()
        {
            return Err(HubError::Revoked);
        }
        Err(HubError::Unauthorized)
    }

    /// Authorize an already-authenticated device for further operations.
    pub fn authenticate(&self, binding: &AuthorityBinding, device: &DeviceId) -> HubResult<Grant> {
        let authority = binding.authority.as_str();
        if let Some(existing) = self
            .store
            .active_grant_for_device(authority, device.as_str())?
        {
            let rights = existing.rights;
            return grant_from_row(existing, rights);
        }
        if self
            .store
            .latest_grant_for_device(authority, device.as_str())?
            .is_some()
        {
            return Err(HubError::Revoked);
        }
        Err(HubError::Unauthorized)
    }

    /// Find a grant including a revoked one, for scoped duplicate recovery.
    pub fn find(&self, binding: &AuthorityBinding, device: &DeviceId) -> HubResult<Option<Grant>> {
        let authority = binding.authority.as_str();
        match self
            .store
            .latest_grant_for_device(authority, device.as_str())?
        {
            Some(row) => {
                let rights = row.rights;
                Ok(Some(grant_from_row(row, rights)?))
            }
            None => Ok(None),
        }
    }

    /// Revoke one grant. The fence is immediate: later authentication fails.
    pub fn revoke(
        &self,
        binding: &AuthorityBinding,
        grant_id: &str,
        reason: &str,
    ) -> HubResult<bool> {
        Ok(self
            .store
            .revoke_grant(binding.authority.as_str(), grant_id, reason, now_unix_ms())?)
    }
}

fn grant_from_row(row: GrantRow, rights: Rights) -> HubResult<Grant> {
    Ok(Grant {
        grant_id: row.grant_id,
        device: DeviceId::parse(row.device_id)?,
        mode: row.mode,
        rights,
        public_key: PublicKeyRef::from_hex(&row.public_key)?,
        revoked: row.revoked_at.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AuthorityId, Rights};

    fn fixture() -> (tempfile::TempDir, Grants, AuthorityBinding) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Arc::new(Store::open(&dir.path().join("hub.sqlite")).expect("store"));
        let grants = Grants::new(store);
        let binding = AuthorityBinding {
            authority: AuthorityId::parse("cloud:acct:ws").expect("authority"),
            mode: ServiceMode::Cloud,
        };
        (dir, grants, binding)
    }

    fn device(value: &str) -> DeviceId {
        DeviceId::parse(value).expect("device")
    }

    fn key(value: &[u8]) -> PublicKeyRef {
        PublicKeyRef::from_public_key(value)
    }

    #[test]
    fn cloud_admission_is_automatic_idempotent_and_authority_scoped() {
        let (_dir, grants, binding) = fixture();
        let first = grants
            .admit_cloud(&binding, &device("phone"), key(b"pk"), Rights::FULL)
            .expect("admit");
        let second = grants
            .admit_cloud(&binding, &device("phone"), key(b"pk"), Rights::FULL)
            .expect("resume");
        assert_eq!(first.grant_id, second.grant_id);
        let other = AuthorityBinding {
            authority: AuthorityId::parse("cloud:acct:other").expect("authority"),
            mode: ServiceMode::Cloud,
        };
        assert!(matches!(
            grants.authenticate(&other, &device("phone")),
            Err(HubError::Unauthorized)
        ));
    }

    #[test]
    fn missing_or_changed_key_requires_recovery() {
        let (_dir, grants, binding) = fixture();
        grants
            .admit_cloud(&binding, &device("phone"), key(b"pk"), Rights::FULL)
            .expect("admit");
        assert!(matches!(
            grants.resume(&binding, &device("phone"), key(b"other")),
            Err(HubError::RecoveryRequired)
        ));
    }

    #[test]
    fn revoked_installation_is_not_restored() {
        let (_dir, grants, binding) = fixture();
        let grant = grants
            .admit_cloud(&binding, &device("phone"), key(b"pk"), Rights::FULL)
            .expect("admit");
        grants
            .revoke(&binding, &grant.grant_id, "owner")
            .expect("revoke");
        assert!(matches!(
            grants.authenticate(&binding, &device("phone")),
            Err(HubError::Revoked)
        ));
        assert!(matches!(
            grants.admit_cloud(&binding, &device("phone"), key(b"pk"), Rights::FULL),
            Err(HubError::Revoked)
        ));
    }

    #[test]
    fn standalone_admits_only_through_a_pairing_claim() {
        let (_dir, grants, _cloud) = fixture();
        let binding = AuthorityBinding {
            authority: AuthorityId::parse("standalone:local").expect("authority"),
            mode: ServiceMode::Standalone,
        };
        assert!(matches!(
            grants.admit_cloud(&binding, &device("phone"), key(b"pk"), Rights::FULL),
            Err(HubError::PairingRequired)
        ));
        let grant = grants
            .admit_paired(&binding, &device("phone"), key(b"pk"), Rights::FULL)
            .expect("claim admission");
        assert_eq!(grant.mode, ServiceMode::Standalone);
        assert!(grants.authenticate(&binding, &device("phone")).is_ok());
    }

    #[test]
    fn rights_are_intersected_on_readmission() {
        let (_dir, grants, binding) = fixture();
        grants
            .admit_cloud(
                &binding,
                &device("phone"),
                key(b"pk"),
                Rights {
                    read: true,
                    ..Rights::NONE
                },
            )
            .expect("admit");
        let resumed = grants
            .admit_cloud(&binding, &device("phone"), key(b"pk"), Rights::FULL)
            .expect("resume");
        assert!(resumed.rights.allows(crate::types::Right::Read));
        assert!(!resumed.rights.allows(crate::types::Right::Command));
    }

    #[test]
    fn public_key_reference_round_trips_and_rejects_bad_hex() {
        let reference = PublicKeyRef::from_public_key(b"public");
        assert_eq!(
            PublicKeyRef::from_hex(&reference.as_hex()).expect("round trip"),
            reference
        );
        assert!(PublicKeyRef::from_hex("zz").is_err());
        assert!(PublicKeyRef::from_hex("00").is_err());
        assert!(!format!("{reference:?}").contains(&reference.as_hex()));
        assert!(!format!("{reference:?}").is_empty());
    }

    #[test]
    fn standalone_paired_admission_reuses_an_existing_grant_and_intersects_rights() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Arc::new(Store::open(&dir.path().join("hub.sqlite")).expect("store"));
        let grants = Grants::new(store);
        let binding = AuthorityBinding {
            authority: AuthorityId::parse("standalone:local").expect("authority"),
            mode: ServiceMode::Standalone,
        };
        grants
            .admit_paired(&binding, &device("phone"), key(b"pk"), Rights::FULL)
            .expect("first grant");
        let resumed = grants
            .admit_paired(
                &binding,
                &device("phone"),
                key(b"pk"),
                Rights {
                    read: true,
                    ..Rights::NONE
                },
            )
            .expect("reuse paired grant");
        assert!(resumed.rights.read);
        assert!(!resumed.rights.command);
        // A different key for the same device requires recovery.
        assert!(matches!(
            grants.admit_paired(&binding, &device("phone"), key(b"other"), Rights::FULL),
            Err(HubError::RecoveryRequired)
        ));
    }

    #[test]
    fn resume_without_a_grant_is_unauthorized() {
        let (_dir, grants, binding) = fixture();
        assert!(matches!(
            grants.resume(&binding, &device("missing"), key(b"pk")),
            Err(HubError::Unauthorized)
        ));
        assert!(matches!(
            grants.authenticate(&binding, &device("missing")),
            Err(HubError::Unauthorized)
        ));
        assert!(grants
            .find(&binding, &device("missing"))
            .expect("find")
            .is_none());
        assert!(!grants.revoke(&binding, "missing", "owner").expect("revoke"));
    }

    #[test]
    fn debug_outputs_omit_keys_and_secrets() {
        let (_dir, grants, binding) = fixture();
        let grant = grants
            .admit_cloud(&binding, &device("phone"), key(b"pk"), Rights::FULL)
            .expect("admit");
        assert!(!format!("{grant:?}").contains(&key(b"pk").as_hex()));
        assert!(!format!("{grants:?}").contains("phone"));
    }
}
