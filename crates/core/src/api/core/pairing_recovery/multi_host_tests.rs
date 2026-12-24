use super::*;
use crate::api::core::test_support::{authorize_extra_host, core};
use crate::api::test_support::FakeAccess;

fn urlencoding(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn invitation(access: &str) -> String {
    format!(
        "whalerein://pair?v=1&access={}&host=host-1&token=t",
        urlencoding(access)
    )
}

#[tokio::test]
async fn startup_preserves_new_generation_pending_pairing_after_revocation() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let primary = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.revoke().await.unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    let pending = core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .unwrap();
    assert!(pending.admission_epoch.is_some());
    drop(core);
    let reopened = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets,
    })
    .unwrap();
    assert_eq!(
        reopened
            .load_pending_pairing(&primary.device_id)
            .unwrap()
            .unwrap()
            .finish
            .claim_id,
        pending.finish.claim_id
    );
    access.host.lock().unwrap().drop_pair_finish_once = false;
    assert_eq!(reopened.resume_pairing().await.unwrap().host_id, "host-2");
}

#[tokio::test]
async fn legacy_pending_without_epoch_recovers_when_no_revocation_occurred() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let primary = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    let key = keys::pending_pairing(&primary.device_id);
    let mut value: serde_json::Value =
        serde_json::from_slice(&secrets.load(&key).unwrap().unwrap()).unwrap();
    value.as_object_mut().unwrap().remove("admission_epoch");
    secrets
        .save(&key, &serde_json::to_vec(&value).unwrap())
        .unwrap();
    assert!(!dir.path().join("pairing-epoch").exists());
    drop(core);
    let reopened = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets,
    })
    .unwrap();
    access.host.lock().unwrap().drop_pair_finish_once = false;
    assert_eq!(reopened.resume_pairing().await.unwrap().host_id, "host-2");
}

#[tokio::test]
async fn legacy_pending_bound_to_completed_marker_is_upgraded_without_losing_finish() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let primary = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.revoke().await.unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    let mut pending = core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .unwrap();
    assert!(pending.admission_marker.is_some());
    pending.admission_epoch = None;
    secrets
        .save(
            &keys::pending_pairing(&primary.device_id),
            &serde_json::to_vec(&pending).unwrap(),
        )
        .unwrap();
    std::fs::remove_file(dir.path().join("pairing-epoch")).unwrap();
    drop(core);
    let reopened = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets,
    })
    .unwrap();
    let migrated = reopened
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .unwrap();
    assert_eq!(migrated.finish.claim_id, pending.finish.claim_id);
    assert!(migrated.admission_epoch.is_some());
    access.host.lock().unwrap().drop_pair_finish_once = false;
    assert_eq!(reopened.resume_pairing().await.unwrap().host_id, "host-2");
}

#[tokio::test]
async fn epoch_write_failure_blocks_repair_and_still_erases_credentials() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let primary = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    std::fs::create_dir(dir.path().join("pairing-epoch")).unwrap();
    assert!(core.revoke().await.is_err());
    assert!(secrets
        .load(&keys::pending_pairing(&primary.device_id))
        .unwrap()
        .is_none());
    assert!(secrets
        .load(&keys::device_token(&primary.device_id))
        .unwrap()
        .is_none());
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
}

#[tokio::test]
async fn missing_local_token_does_not_discard_an_unproven_pending_pairing() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let primary = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    let claim = core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .unwrap()
        .finish
        .claim_id;
    secrets
        .delete(&keys::device_token(&primary.device_id))
        .unwrap();
    assert!(matches!(
        core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await,
        Err(CoreError::NotPaired)
    ));
    assert_eq!(
        core.load_pending_pairing(&primary.device_id)
            .unwrap()
            .unwrap()
            .finish
            .claim_id,
        claim
    );
    drop(core);
    let reopened = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets,
    })
    .unwrap();
    assert_eq!(
        reopened
            .load_pending_pairing(&primary.device_id)
            .unwrap()
            .unwrap()
            .finish
            .claim_id,
        claim
    );
}

#[cfg(windows)]
#[test]
fn windows_sharing_violation_is_retryable() {
    assert_eq!(
        pairing_admission_error(std::io::Error::from_raw_os_error(32)).code(),
        "unavailable"
    );
}

#[cfg(unix)]
#[test]
fn unix_epipe_is_not_a_windows_sharing_violation() {
    let error = pairing_admission_error(std::io::Error::from_raw_os_error(32));
    assert_eq!(error.code(), "invalid_configuration");
    let busy = pairing_admission_error(std::io::Error::from(std::io::ErrorKind::WouldBlock));
    assert_eq!(busy.code(), "unavailable");
}

#[tokio::test]
async fn contended_pairing_commit_is_retryable_unavailable_and_preserves_credentials() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let primary = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    let pending = core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .unwrap();
    let token = secrets
        .load(&keys::device_token(&primary.device_id))
        .unwrap();
    let guard =
        crate::security::device::ProfileLock::acquire_admission_waiting(dir.path()).unwrap();
    let error = core
        .finish_pairing_config(
            pending.config,
            &pending.finish.device_token,
            pending.admission_marker.as_deref(),
            pending.admission_epoch.as_deref(),
        )
        .unwrap_err();
    assert_eq!(error.code(), "unavailable");
    assert_eq!(
        secrets
            .load(&keys::device_token(&primary.device_id))
            .unwrap(),
        token
    );
    assert!(core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .is_some());
    drop(guard);
}

#[tokio::test]
async fn old_finish_cannot_overwrite_fresh_pair_after_revocation_marker_is_cleared() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let primary = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    let stale = core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .unwrap();
    core.revoke().await.unwrap();
    access.host.lock().unwrap().drop_pair_finish_once = false;
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let current = secrets
        .load(&keys::device_token(&primary.device_id))
        .unwrap()
        .unwrap();
    assert!(core
        .finish_pairing_config(
            stale.config,
            &stale.finish.device_token,
            stale.admission_marker.as_deref(),
            stale.admission_epoch.as_deref(),
        )
        .is_err());
    assert_eq!(
        secrets
            .load(&keys::device_token(&primary.device_id))
            .unwrap()
            .unwrap(),
        current
    );
}

#[tokio::test]
async fn finish_received_before_global_revoke_cannot_restore_credentials_afterward() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let primary = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    let pending = core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .unwrap();
    core.revoke().await.unwrap();
    let result = core.finish_pairing_config(
        pending.config,
        &pending.finish.device_token,
        pending.admission_marker.as_deref(),
        pending.admission_epoch.as_deref(),
    );
    assert!(result.is_err());
    assert!(secrets
        .load(&keys::device_token(&primary.device_id))
        .unwrap()
        .is_none());
    assert!(!core.is_paired());
}

#[tokio::test]
async fn in_flight_hello_cannot_write_pending_after_global_revocation() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let first = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let before;
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.pair_hello_delay_ms = 800;
        before = host.pair_hello_calls;
    }
    let scoped = core.clone();
    let uri = access.pairing_uri();
    let in_flight =
        tokio::spawn(async move { scoped.pair(&uri, |_| PairingDecision::approve()).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while access.host.lock().unwrap().pair_hello_calls == before {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    core.revoke().await.unwrap();
    assert!(matches!(in_flight.await.unwrap(), Err(CoreError::Revoked)));
    assert!(secrets
        .load(&keys::pending_pairing(&first.device_id))
        .unwrap()
        .is_none());
    assert!(secrets
        .load(&keys::device_token(&first.device_id))
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn global_revocation_redaction_failure_still_erases_token_and_reports_unverified() {
    use crate::security::{MemorySecretStore, SecretError, SecretStore};
    use std::sync::atomic::{AtomicBool, Ordering};
    struct FaultStore {
        inner: MemorySecretStore,
        fail: AtomicBool,
    }
    impl SecretStore for FaultStore {
        fn load(&self, key: &str) -> Result<Option<Vec<u8>>, SecretError> {
            self.inner.load(key)
        }
        fn save(&self, key: &str, value: &[u8]) -> Result<(), SecretError> {
            if key.starts_with("whalerein:v1:pairing-history:") && self.fail.load(Ordering::SeqCst)
            {
                return Err(SecretError::Failed);
            }
            self.inner.save(key, value)
        }
        fn delete(&self, key: &str) -> Result<(), SecretError> {
            self.inner.delete(key)
        }
    }
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(FaultStore {
        inner: MemorySecretStore::new(),
        fail: AtomicBool::new(false),
    });
    let core = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets: secrets.clone(),
    })
    .unwrap();
    let primary = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    // Descriptor-anchored SQLite provenance is a Unix-only precondition;
    // the credential-erasure and unverified-retention assertions run on all OSes.
    #[cfg(unix)]
    {
        let guard =
            crate::security::device::ProfileLock::acquire_admission_waiting(dir.path()).unwrap();
        let cache = core.cache().unwrap();
        assert!(cache
            .pending_commands_from_existing(guard.directory(), dir.path())
            .is_ok());
    }
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    assert!(core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .is_some());
    secrets.fail.store(true, Ordering::SeqCst);
    let outcome = core.revoke().await.unwrap();
    assert_eq!(
        outcome.retention,
        crate::api::RevocationRetention::Unverified
    );
    assert!(secrets
        .load(&keys::pending_pairing(&primary.device_id))
        .unwrap()
        .is_none());
    assert!(secrets
        .load(&keys::device_token(&primary.device_id))
        .unwrap()
        .is_none());
    drop(core);
    secrets.fail.store(false, Ordering::SeqCst);
    let reopened = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets: secrets.clone(),
    })
    .unwrap();
    assert!(reopened.revoked_identity_retention_unverified().unwrap());
    assert!(secrets
        .load(&keys::pending_pairing(&primary.device_id))
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn global_revocation_removes_pending_pairing_credentials_but_retains_redacted_identity() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let primary = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    let pending = core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .unwrap();
    let claim = pending.finish.claim_id.clone();
    let token = pending.finish.device_token.clone();
    core.revoke().await.unwrap();
    assert!(matches!(
        core.save_pending_pairing(&pending, None),
        Err(CoreError::Revoked)
    ));
    assert!(secrets
        .load(&keys::pending_pairing(&primary.device_id))
        .unwrap()
        .is_none());
    let history = core.pairing_history().unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].claim_id, claim);
    assert_eq!(history[0].status, "unconfirmed_revoked");
    assert!(!serde_json::to_string(&history).unwrap().contains(&token));
    core.settle_pairing_terminal(&pending, &CoreError::PairingCommittedUnavailable)
        .unwrap();
    assert_eq!(
        core.pairing_history().unwrap()[0].status,
        "committed_unavailable"
    );
    assert!(secrets
        .load(&keys::pending_pairing(&primary.device_id))
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn revoked_primary_changed_pin_is_rejected_before_prompt_or_finish() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    let original = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.identity = crate::security::StaticIdentity::generate();
        host.hide_primary_from_hosts = true;
        host.extra_host = true;
    }
    let before = access.host.lock().unwrap().pair_finish_calls;
    let prompted = std::sync::atomic::AtomicBool::new(false);
    let result = core
        .pair(&access.pairing_uri(), |_| {
            prompted.store(true, std::sync::atomic::Ordering::SeqCst);
            PairingDecision::approve()
        })
        .await;
    assert!(matches!(result, Err(CoreError::Security(_))));
    assert!(!prompted.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(access.host.lock().unwrap().pair_finish_calls, before);
    assert!(core
        .load_pending_pairing(&original.device_id)
        .unwrap()
        .is_none());
    assert_eq!(
        core.confirmed_host_fingerprint("host-1").unwrap(),
        original.fingerprint
    );
}

#[tokio::test]
async fn revoked_primary_repair_preserves_other_host_and_recovers_lost_finish() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let primary = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let first_key = {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        std::mem::replace(
            &mut host.identity,
            crate::security::StaticIdentity::generate(),
        )
    };
    let second = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-1".into();
        host.identity = first_key;
        host.hide_primary_from_hosts = true;
        host.extra_host = true;
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    assert!(core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .is_some());
    access.host.lock().unwrap().drop_pair_finish_once = false;
    drop(core);
    let core = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets,
    })
    .unwrap();
    let repaired = core.resume_pairing().await.unwrap();
    assert_eq!(repaired.host_id, "host-1");
    assert_eq!(
        core.confirmed_host_fingerprint("host-1").unwrap(),
        primary.fingerprint
    );
    assert_eq!(
        core.confirmed_host_fingerprint("host-2").unwrap(),
        second.fingerprint
    );
}

#[tokio::test]
async fn additional_host_pin_mismatch_is_rejected_before_confirmation() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
    }
    let second = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().identity = crate::security::StaticIdentity::generate();
    let prompted = std::sync::atomic::AtomicBool::new(false);
    let result = core
        .pair(&access.pairing_uri(), |_| {
            prompted.store(true, std::sync::atomic::Ordering::SeqCst);
            PairingDecision::approve()
        })
        .await;
    assert!(matches!(result, Err(CoreError::Security(_))));
    assert!(!prompted.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        core.confirmed_host_fingerprint("host-2").unwrap(),
        second.fingerprint
    );
}

#[tokio::test]
async fn unexpected_http_status_with_fenced_code_keeps_pending_finish() {
    for status in [500, 401] {
        let access = FakeAccess::start().await;
        let dir = tempfile::tempdir().unwrap();
        let (core, _) = core(dir.path());
        let first = core
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        {
            let mut host = access.host.lock().unwrap();
            host.host_id = "host-2".into();
            host.identity = crate::security::StaticIdentity::generate();
            host.fence_pair_finish_once = true;
            host.fence_pair_finish_status = status;
        }
        let error = core
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap_err();
        assert_ne!(error.code(), "pairing_fenced");
        assert!(core
            .load_pending_pairing(&first.device_id)
            .unwrap()
            .is_some());
    }
}

#[tokio::test]
async fn committed_pairing_history_save_failure_keeps_pending_and_retry_is_idempotent() {
    use crate::security::{MemorySecretStore, SecretError, SecretStore};
    use std::sync::atomic::{AtomicBool, Ordering};
    struct FailingHistory {
        inner: MemorySecretStore,
        fail: AtomicBool,
    }
    impl SecretStore for FailingHistory {
        fn load(&self, key: &str) -> Result<Option<Vec<u8>>, SecretError> {
            self.inner.load(key)
        }
        fn save(&self, key: &str, value: &[u8]) -> Result<(), SecretError> {
            if key.starts_with("whalerein:v1:pairing-history:") && self.fail.load(Ordering::SeqCst)
            {
                return Err(SecretError::Failed);
            }
            self.inner.save(key, value)
        }
        fn delete(&self, key: &str) -> Result<(), SecretError> {
            self.inner.delete(key)
        }
    }
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(FailingHistory {
        inner: MemorySecretStore::new(),
        fail: AtomicBool::new(false),
    });
    let core = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets: secrets.clone(),
    })
    .unwrap();
    let primary = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    let pending = core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .unwrap();
    secrets.fail.store(true, Ordering::SeqCst);
    assert!(core
        .settle_pairing_terminal(&pending, &CoreError::PairingCommittedUnavailable)
        .is_err());
    assert!(core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .is_some());
    secrets.fail.store(false, Ordering::SeqCst);
    core.settle_pairing_terminal(&pending, &CoreError::PairingCommittedUnavailable)
        .unwrap();
    core.settle_pairing_terminal(&pending, &CoreError::PairingCommittedUnavailable)
        .unwrap();
    assert_eq!(core.pairing_history().unwrap().len(), 1);
    assert!(core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn committed_unavailable_is_recorded_without_secret_before_new_invitation() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let primary = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    let pending = core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .unwrap();
    let claim = pending.finish.claim_id.clone();
    let credential = pending.finish.device_token.clone();
    drop(core);
    let core = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets: secrets.clone(),
    })
    .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.drop_pair_finish_once = false;
        host.committed_pair_finish_status = Some(409);
        host.token = "fresh-invitation".into();
    }
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    assert_eq!(paired.host_id, "host-2");
    let history = core.pairing_history().unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].claim_id, claim);
    assert_eq!(history[0].host_id, "host-2");
    assert_eq!(history[0].status, "committed_unavailable");
    assert!(!serde_json::to_string(&history)
        .unwrap()
        .contains(&credential));
    assert!(core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .is_none());
    assert_eq!(
        core.confirmed_host_fingerprint("host-1").unwrap(),
        primary.fingerprint
    );
    drop(core);
    let reopened = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets,
    })
    .unwrap();
    assert_eq!(reopened.pairing_history().unwrap(), history);
}

#[tokio::test]
async fn hello_only_exposes_valid_fenced_status_and_never_completed_proof() {
    for (code, status, expected) in [
        (
            whalerein_proto::ErrorCode::PairingFenced,
            409,
            "pairing_fenced",
        ),
        (
            whalerein_proto::ErrorCode::PairingFenced,
            500,
            "security_error",
        ),
        (
            whalerein_proto::ErrorCode::PairingCommittedUnavailable,
            409,
            "security_error",
        ),
        (
            whalerein_proto::ErrorCode::PairingCommittedUnavailable,
            500,
            "security_error",
        ),
        (
            whalerein_proto::ErrorCode::PairingCommittedUnconfirmed,
            409,
            "security_error",
        ),
        (
            whalerein_proto::ErrorCode::PairingCommittedUnconfirmed,
            500,
            "security_error",
        ),
    ] {
        let access = FakeAccess::start().await;
        let dir = tempfile::tempdir().unwrap();
        let (core, _) = core(dir.path());
        let first = core
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        {
            let mut host = access.host.lock().unwrap();
            host.host_id = "host-2".into();
            host.identity = crate::security::StaticIdentity::generate();
            host.hello_terminal_response = Some((code, status));
        }
        let error = core
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap_err();
        assert_eq!(error.code(), expected);
        assert!(core
            .load_pending_pairing(&first.device_id)
            .unwrap()
            .is_none());
    }
}

#[tokio::test]
async fn committed_active_without_host_confirmation_records_uncertainty() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.unconfirmed_pair_finish_status = Some(409);
    }
    let error = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap_err();
    assert_eq!(error.code(), "pairing_committed_unconfirmed");
    let history = core.pairing_history().unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status, "committed_host_confirmation_unknown");
    assert!(core
        .load_pending_pairing(&core.current_config().unwrap().device_id)
        .unwrap()
        .is_some());
    access.host.lock().unwrap().unconfirmed_pair_finish_status = Some(409);
    assert_eq!(
        core.resume_pairing().await.unwrap_err().code(),
        "pairing_committed_unconfirmed"
    );
    assert_eq!(core.pairing_history().unwrap().len(), 1);
    access.host.lock().unwrap().committed_pair_finish_status = Some(409);
    assert_eq!(
        core.resume_pairing().await.unwrap_err().code(),
        "pairing_committed_unavailable"
    );
    assert_eq!(
        core.pairing_history().unwrap()[0].status,
        "committed_unavailable"
    );
    assert!(core
        .load_pending_pairing(&core.current_config().unwrap().device_id)
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn unconfirmed_history_advances_after_original_pairing_is_confirmed() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    let primary = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.unconfirmed_pair_finish_status = Some(409);
    }
    assert_eq!(
        core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap_err()
            .code(),
        "pairing_committed_unconfirmed"
    );
    assert!(core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .is_some());
    let recovered = core.resume_pairing().await.unwrap();
    assert_eq!(recovered.host_id, "host-2");
    assert_eq!(core.pairing_history().unwrap()[0].status, "confirmed");
    assert!(core
        .load_pending_pairing(&primary.device_id)
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn committed_unavailable_wrong_http_status_retains_pending() {
    for (unconfirmed, status) in [(false, 401), (false, 500), (true, 401), (true, 500)] {
        let access = FakeAccess::start().await;
        let dir = tempfile::tempdir().unwrap();
        let (core, _) = core(dir.path());
        let primary = core
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        {
            let mut host = access.host.lock().unwrap();
            host.host_id = "host-2".into();
            host.identity = crate::security::StaticIdentity::generate();
            if unconfirmed {
                host.unconfirmed_pair_finish_status = Some(status);
            } else {
                host.committed_pair_finish_status = Some(status);
            }
        }
        let error = core
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap_err();
        assert_ne!(error.code(), "pairing_committed_unavailable");
        assert_ne!(error.code(), "pairing_committed_unconfirmed");
        assert!(core
            .load_pending_pairing(&primary.device_id)
            .unwrap()
            .is_some());
        assert!(core.pairing_history().unwrap().is_empty());
    }
}

#[tokio::test]
async fn new_invitation_keeps_unproven_pending_finish_after_transport_failure() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let first = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    let old = core
        .load_pending_pairing(&first.device_id)
        .unwrap()
        .unwrap()
        .finish
        .claim_id;
    drop(core);
    let core = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets,
    })
    .unwrap();
    access.host.lock().unwrap().token = "new-invitation".into();
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    assert_eq!(
        core.load_pending_pairing(&first.device_id)
            .unwrap()
            .unwrap()
            .finish
            .claim_id,
        old
    );
    access.host.lock().unwrap().drop_pair_finish_once = false;
    assert_eq!(core.resume_pairing().await.unwrap().host_id, "host-2");
}

#[tokio::test]
async fn new_invitation_clears_only_proven_fenced_pending_finish_after_restart() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    drop(core);
    let core = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets,
    })
    .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.drop_pair_finish_once = false;
        host.fence_pair_finish_once = true;
        host.token = "new-invitation".into();
    }
    let result = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    assert_eq!(result.host_id, "host-2");
    assert!(core
        .load_pending_pairing(&result.device_id)
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn additional_host_lost_finish_recovers_without_overwriting_primary_pin() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let first = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    assert_eq!(core.current_config().unwrap().host_id, "host-1");
    access.host.lock().unwrap().drop_pair_finish_once = false;
    drop(core);
    let core = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets,
    })
    .unwrap();
    let second = core.resume_pairing().await.unwrap();
    assert_eq!(second.host_id, "host-2");
    assert_eq!(
        core.confirmed_host_fingerprint("host-1").unwrap(),
        first.fingerprint
    );
    assert_eq!(
        core.confirmed_host_fingerprint("host-2").unwrap(),
        second.fingerprint
    );
}

#[tokio::test]
async fn additional_host_pairing_preserves_primary_and_confirmed_pins_after_restart() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let first = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
    }
    let second = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    assert_ne!(first.fingerprint, second.fingerprint);
    let config = core.current_config().unwrap();
    assert_eq!(config.host_id, "host-1");
    assert_eq!(
        config.host_fingerprint.as_deref(),
        Some(first.fingerprint.as_str())
    );
    assert_eq!(
        config.host_fingerprints.get("host-2"),
        Some(&second.fingerprint)
    );
    drop(core);
    let reopened = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets,
    })
    .unwrap();
    assert_eq!(
        reopened.confirmed_host_fingerprint("host-1").unwrap(),
        first.fingerprint
    );
    assert_eq!(
        reopened.confirmed_host_fingerprint("host-2").unwrap(),
        second.fingerprint
    );
}

#[tokio::test]
async fn additional_host_pairing_and_lost_finish_recovery_accept_a_slashless_origin() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let first = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    // A route refresh may persist Central's slashless origin spelling.
    let mut config = core.config_store().load().unwrap().unwrap();
    assert!(config.access_url.ends_with('/'));
    config.access_url = config.access_url.trim_end_matches('/').to_string();
    let slashless_origin = config.access_url.clone();
    core.config_store().save(&config).unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
        host.drop_pair_finish_once = true;
    }
    assert!(core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .is_err());
    assert_eq!(core.current_config().unwrap().host_id, "host-1");
    access.host.lock().unwrap().drop_pair_finish_once = false;
    drop(core);
    let reopened = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets,
    })
    .unwrap();
    let second = reopened.resume_pairing().await.unwrap();
    assert_eq!(second.host_id, "host-2");
    let config = reopened.current_config().unwrap();
    assert_eq!(
        config.host_fingerprint.as_deref(),
        Some(first.fingerprint.as_str())
    );
    assert_eq!(
        config.host_fingerprints.get("host-2"),
        Some(&second.fingerprint)
    );
    assert_eq!(config.access_url, slashless_origin);
}

#[tokio::test]
async fn preflight_is_side_effect_free_and_reports_invitation_facts() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("standalone.toml");
    Core::write_config(&file, &ClientConfig::new(ClientService::Standalone, "data")).unwrap();
    let core = Core::open(&file, Arc::new(crate::api::MemorySecretStore::new())).unwrap();
    let data_dir = directory.path().join("data");
    assert!(!data_dir.exists());

    let preflight = core
        .pairing_preflight(&invitation("http://192.168.1.20:8080"))
        .unwrap();
    assert_eq!(preflight.access_origin, "http://192.168.1.20:8080/");
    assert_eq!(preflight.host_id, "host-1");
    assert!(preflight.is_insecure_http);
    assert!(preflight.is_local_network);
    assert!(preflight.conflicts_with_bound_origin.is_none());
    // Preflight must not create the instance state a real attempt needs.
    assert!(!data_dir.exists(), "preflight created instance state");
    assert!(!core.is_paired());

    assert!(matches!(
        core.pairing_preflight("whalerein://pair?v=2&access=x&host=h&token=t"),
        Err(CoreError::InvitationInvalid)
    ));
}

#[tokio::test]
async fn a_bound_origin_names_the_conflict_and_refuses_a_plaintext_downgrade() {
    let access = FakeAccess::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (core, _secrets) = core(directory.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    // Bind the profile to a different HTTPS origin without contacting it.
    let mut config = core.current_config().unwrap();
    config.access_url = "https://access.test:8443/".into();
    core.config_store().save(&config).unwrap();
    *core.config.write().unwrap() = Some(config);

    // Preflight reports the bound origin for a different server.
    let conflict = core
        .pairing_preflight(&invitation("https://other.test"))
        .unwrap();
    assert_eq!(
        conflict.conflicts_with_bound_origin.as_deref(),
        Some("https://access.test:8443/")
    );

    // The connect path refuses the same-authority plaintext resubmission before
    // any Access call.
    let error = core
        .connect_standalone(&invitation("http://access.test:8443"), |_| {
            PairingDecision::approve()
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, CoreError::InsecureDowngrade),
        "unexpected downgrade classification: {error:?}"
    );

    // A different server is a mismatch that names the bound origin.
    let error = core
        .connect_standalone(&invitation("https://other.test"), |_| {
            PairingDecision::approve()
        })
        .await
        .unwrap_err();
    assert!(matches!(
        &error,
        CoreError::ServerMismatch { bound_origin } if bound_origin == "https://access.test:8443/"
    ));
    assert_eq!(error.code(), "server_mismatch");
}

#[tokio::test]
async fn removing_one_host_keeps_the_other_host_and_its_cache() {
    let access = FakeAccess::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (core, _secrets) = core(directory.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    authorize_extra_host(&core);
    core.save_draft("host-1", "s-1", "draft-one").unwrap();
    core.save_draft("host-2", "s-2", "draft-two").unwrap();

    core.remove_standalone_host("host-2").await.unwrap();

    let config = core.current_config().unwrap();
    assert_eq!(config.host_id, "host-1");
    assert!(config.host_fingerprints.is_empty());
    assert!(config.host_grant_ids.is_empty());
    assert_eq!(
        core.load_draft("host-1", "s-1").unwrap().as_deref(),
        Some("draft-one")
    );
    assert_eq!(core.load_draft("host-2", "s-2").unwrap(), None);

    assert!(matches!(
        core.remove_standalone_host("host-9").await,
        Err(CoreError::NotFound(_))
    ));
    assert!(matches!(
        core.remove_standalone_host("../escape").await,
        Err(CoreError::InvalidInput(_))
    ));
}

#[tokio::test]
async fn removing_the_selected_default_host_retires_the_persisted_default_pointer() {
    let access = FakeAccess::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (core, _secrets) = core(directory.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    authorize_extra_host(&core);
    access.host.lock().unwrap().extra_host = true;
    // The user selected the sibling Host as their default computer.
    core.select_default_host("host-2").await.unwrap();
    assert_eq!(core.default_host().unwrap().as_deref(), Some("host-2"));

    core.remove_standalone_host("host-2").await.unwrap();

    // The persisted default pointer must not keep naming the removed Host.
    assert_eq!(
        core.default_host().unwrap(),
        None,
        "a removed Host must not stay the persisted default Host"
    );
    // An unqualified operation therefore resolves against the one remaining
    // authorized Host instead of failing on a stale pointer.
    assert_eq!(
        core.resolve_operation_host(None).await.unwrap(),
        "host-1",
        "the remaining authorized Host is the only possible target"
    );
}

#[tokio::test]
async fn removing_the_primary_host_promotes_the_remaining_pin() {
    let access = FakeAccess::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (core, _secrets) = core(directory.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    // This fixture builds Core without an instance file, so pairing does not
    // persist a default Host. Select the primary explicitly: without it the
    // post-removal assertion below would pass vacuously on the pre-fix code.
    core.select_default_host("host-1").await.unwrap();
    authorize_extra_host(&core);
    let expected_grant = core
        .current_config()
        .unwrap()
        .host_grant_id_for("host-2")
        .map(str::to_owned);

    core.remove_standalone_host("host-1").await.unwrap();

    // Pairing had selected host-1; the promoted sibling must not inherit a
    // default pointer that still names the removed primary Host.
    assert_eq!(core.default_host().unwrap(), None);
    let config = core.current_config().unwrap();
    assert_eq!(config.host_id, "host-2");
    assert_eq!(
        config.host_fingerprint,
        config
            .host_fingerprints
            .values()
            .next()
            .cloned()
            .or(config.host_fingerprint.clone())
    );
    assert!(config.host_fingerprint.is_some());
    assert_eq!(config.host_grant_id, expected_grant);
    assert!(config.host_grant_ids.is_empty());
}

#[tokio::test]
async fn removing_the_last_host_unpairs_but_keeps_the_instance() {
    let access = FakeAccess::start().await;
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("standalone.toml");
    Core::write_config(&file, &ClientConfig::new(ClientService::Standalone, "data")).unwrap();
    let core = Core::open(&file, Arc::new(crate::api::MemorySecretStore::new())).unwrap();
    let outcome = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    assert!(core.is_paired());

    core.remove_standalone_host(&outcome.host_id).await.unwrap();

    assert_eq!(core.default_host().unwrap(), None);
    assert!(!core.is_paired());
    assert!(core.current_config().is_none());
    assert!(core.config_store().load().unwrap().is_none());
    // The instance itself survives: the TOML, data directory and identity stay.
    assert!(file.is_file());
    assert!(directory.path().join("data").is_dir());
    assert!(core.device_identity().is_ok());
}

#[tokio::test]
async fn host_removal_is_rejected_for_a_cloud_instance() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("cloud.toml");
    Core::write_config(
        &file,
        &ClientConfig::new(ClientService::WhaleReinCloud, "data"),
    )
    .unwrap();
    let core = Core::open(&file, Arc::new(crate::api::MemorySecretStore::new())).unwrap();
    assert!(matches!(
        core.remove_standalone_host("host-1").await,
        Err(CoreError::InvalidInput(_))
    ));
}
