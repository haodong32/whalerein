//! Compatibility bootstrap for tests that still construct a profile-based Core.

use super::*;

impl Core {
    pub fn new(mut options: CoreOptions) -> CoreResult<Self> {
        let root = options.data_dir.clone();
        let existed = root.exists();
        std::fs::create_dir_all(&root)
            .map_err(|_| CoreError::Config("data directory could not be created".into()))?;
        #[cfg(unix)]
        if !existed {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut open = std::fs::OpenOptions::new();
            open.read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            let directory = open.open(&root).map_err(|_| {
                CoreError::Config("data directory could not be opened safely".into())
            })?;
            if !directory
                .metadata()
                .map_err(|_| CoreError::Config("data directory could not be inspected".into()))?
                .is_dir()
            {
                return Err(CoreError::Config(
                    "data directory is not a directory".into(),
                ));
            }
            directory
                .set_permissions(std::fs::Permissions::from_mode(0o700))
                .map_err(|_| {
                    CoreError::Config("data directory permissions could not be set".into())
                })?;
        }
        #[cfg(not(unix))]
        let _ = existed;
        // The shared activation lease is acquired before the active profile is
        // resolved: a switch that completes while this process waits cannot
        // leave Core on a selection the lease no longer covers.
        let activation = Arc::new(crate::profiles::ActivationGuard::shared(&root)?);
        let profiles = crate::profiles::Profiles::new(&root);
        let profile = profiles.resolve_active(&options.secrets)?;
        options.data_dir = profile.state_dir.clone();
        let store = ConfigStore::new(&options.data_dir);
        let startup_marker = revoked_commands::marker(&options.data_dir)?;
        let config = match store.load() {
            Ok(config) => config,
            Err(error)
                if startup_marker
                    .as_ref()
                    .is_some_and(|value| value.starts_with("confirmed:")) =>
            {
                if let Some(device_id) = crate::security::device::existing_device_id(
                    &options.secrets,
                    &options.data_dir,
                )? {
                    let guard = crate::security::device::ProfileLock::acquire_admission_waiting(
                        &options.data_dir,
                    )
                    .map_err(|_| CoreError::Config("profile admission lock unavailable".into()))?;
                    if revoked_commands::marker_in(guard.directory())? == startup_marker {
                        Self::clear_pairing_secrets_with(&options.secrets, &device_id)?;
                    }
                }
                return Err(CoreError::Internal(format!(
                    "revocation cleanup requires manual inspection; configuration could not be read ({})",
                    error.code()
                )));
            }
            Err(error) => return Err(error),
        };
        let mut core = Self::from_parts(options, config, None, Arc::default(), None);
        core.profile = Some(profile);
        core._activation = Some(activation);
        if startup_marker
            .as_deref()
            .and_then(revoked_commands::confirmed_phase)
            == Some("conflict")
        {
            let configured_device = core.current_config().map(|config| config.device_id);
            if let Some(device_id) = crate::security::device::existing_device_id(
                &core.options.secrets,
                &core.options.data_dir,
            )?
            .or_else(|| configured_device.clone())
            {
                let guard = crate::security::device::ProfileLock::acquire_admission_waiting(
                    &core.options.data_dir,
                )
                .map_err(|_| CoreError::Config("profile admission lock unavailable".into()))?;
                if revoked_commands::marker_in(guard.directory())? == startup_marker {
                    let pending =
                        core.redact_pending_pairing_after_revocation(&device_id, guard.directory());
                    let secrets = core.clear_local_pairing_secrets(&device_id);
                    pending?;
                    secrets?;
                    if configured_device.is_some() {
                        return Err(CoreError::Internal("revocation cleanup requires manual inspection; command retention is unverified".into()));
                    }
                }
            }
        } else if startup_marker
            .as_ref()
            .is_some_and(|v| v.starts_with("confirmed"))
        {
            if let Some(config) = core.current_config() {
                core.clear_local_pairing_inner(&config.device_id, true, startup_marker.as_deref())?;
            } else if let Some(device_id) = crate::security::device::existing_device_id(
                &core.options.secrets,
                &core.options.data_dir,
            )? {
                #[cfg(feature = "protocol-testing")]
                if let Some(path) = std::env::var_os("WHALEREIN_TEST_STARTUP_FENCE_BARRIER") {
                    let path = std::path::PathBuf::from(path);
                    std::fs::write(&path, b"paused")
                        .map_err(|_| CoreError::Internal("test barrier failed".into()))?;
                    while path.exists() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                core.resume_unconfigured_revocation(
                    &device_id,
                    startup_marker.as_deref().expect("confirmed marker"),
                )?;
            }
        }
        Ok(core)
    }

    pub(super) fn resume_unconfigured_revocation(
        &self,
        device_id: &str,
        expected: &str,
    ) -> CoreResult<()> {
        let _admission =
            crate::security::device::ProfileLock::acquire_admission_waiting(&self.options.data_dir)
                .map_err(|_| CoreError::Config("profile admission lock unavailable".into()))?;
        if revoked_commands::marker_in(_admission.directory())?.as_deref() == Some(expected)
            && self.config_store().load()?.is_none()
        {
            revoked_commands::ensure_pairing_epoch_in(_admission.directory())?;
            if self
                .redact_pending_pairing_after_revocation(device_id, _admission.directory())
                .is_err()
            {
                revoked_commands::write_marker_in(_admission.directory(), "confirmed-lost")?;
            }
            self.clear_local_pairing_credentials(device_id, _admission.directory(), None)?;
        } else {
            *self.config.write().expect("config lock") = self.config_store().load()?;
        }
        Ok(())
    }

    /// Resolved local profile for this regional Core instance. Native account
    /// sign-in and directory reads use the account client.
    pub fn profile(&self) -> &crate::profiles::ProfileContext {
        self.profile.as_ref().expect("legacy profile")
    }
}
