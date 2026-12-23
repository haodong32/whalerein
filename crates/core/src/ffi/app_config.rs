//! UniFFI wrappers over the authoritative app-configuration document.
//!
//! All document shape, validation, commit-order and CA-staging rules live in
//! [`crate::app_config`]. These functions only translate FFI strings into paths
//! and map [`crate::app_state::AppError`] into the boundary error type, so the
//! shells see the same operations Rust uses directly.

use std::path::Path;

use super::FfiError;
use crate::app_config::{self, AppConfigView, InstanceInput};

/// Create the document on first launch and materialize its active instance.
#[uniffi::export]
pub fn app_config_bootstrap(path: String) -> Result<AppConfigView, FfiError> {
    Ok(app_config::bootstrap(Path::new(&path))?)
}

/// Read the authoritative document without writing anything.
#[uniffi::export]
pub fn app_config_read(path: String) -> Result<AppConfigView, FfiError> {
    Ok(app_config::read(Path::new(&path))?)
}

/// Validate a candidate instance without changing the document.
#[uniffi::export]
pub fn app_config_validate_instance(
    path: String,
    input: InstanceInput,
) -> Result<AppConfigView, FfiError> {
    Ok(app_config::validate_instance(Path::new(&path), &input)?)
}

/// Save one instance and materialize it before committing the document.
#[uniffi::export]
pub fn app_config_save_instance(
    path: String,
    input: InstanceInput,
) -> Result<AppConfigView, FfiError> {
    Ok(app_config::save_instance(Path::new(&path), input)?)
}

/// Make one existing instance the startup selection.
#[uniffi::export]
pub fn app_config_set_active(path: String, id: String) -> Result<AppConfigView, FfiError> {
    Ok(app_config::set_active(Path::new(&path), &id)?)
}

/// Materialize one instance without changing the active selection.
///
/// A shell calls this before it opens a non-active instance (service switch,
/// temporary Standalone bridge). It is idempotent and never rewrites the app
/// document.
#[uniffi::export]
pub fn app_config_prepare_instance(path: String, id: String) -> Result<AppConfigView, FfiError> {
    Ok(app_config::prepare_instance(Path::new(&path), &id)?)
}

/// Remove one non-active instance entry. Instance data is left on disk.
#[uniffi::export]
pub fn app_config_remove_instance(path: String, id: String) -> Result<AppConfigView, FfiError> {
    Ok(app_config::remove_instance(Path::new(&path), &id)?)
}

/// Remove the local Cloud instance and its CA bundle.
#[uniffi::export]
pub fn app_config_remove_cloud_ca(path: String, id: String) -> Result<AppConfigView, FfiError> {
    Ok(app_config::remove_cloud_ca(Path::new(&path), &id)?)
}

/// Remove the Standalone CA reference and delete the instance-owned bundle.
#[uniffi::export]
pub fn app_config_remove_ca(path: String, id: String) -> Result<AppConfigView, FfiError> {
    Ok(app_config::remove_ca(Path::new(&path), &id)?)
}

/// Persist only the App-section reasoning visibility flag.
#[uniffi::export]
pub fn app_config_set_reasoning_visible(
    path: String,
    visible: bool,
) -> Result<AppConfigView, FfiError> {
    Ok(app_config::set_reasoning_visible(
        Path::new(&path),
        visible,
    )?)
}

/// Persist the composer default while a turn is running.
#[uniffi::export]
pub fn app_config_set_default_running_delivery(
    path: String,
    mode: String,
) -> Result<AppConfigView, FfiError> {
    Ok(app_config::set_default_running_delivery(
        Path::new(&path),
        &mode,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::ErrorCode;

    #[test]
    fn prepare_instance_through_uniffi_materializes_without_activating() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("client/app.toml");
        let path = path.to_string_lossy().into_owned();
        let view = app_config_bootstrap(path.clone()).unwrap();
        assert_eq!(view.app.active_instance_id, "cloud-production");
        let standalone = view
            .instances
            .iter()
            .find(|instance| instance.id == "standalone")
            .unwrap();
        let config_path = standalone.config_path.clone();
        std::fs::remove_file(&config_path).unwrap();

        let prepared = app_config_prepare_instance(path.clone(), "standalone".to_owned()).unwrap();
        assert_eq!(prepared.app.active_instance_id, "cloud-production");
        assert!(std::path::Path::new(&config_path).is_file());
        // Idempotent and explicit about an unknown instance.
        app_config_prepare_instance(path.clone(), "standalone".to_owned()).unwrap();
        let error = app_config_prepare_instance(path, "missing".to_owned()).unwrap_err();
        assert_eq!(error.app_error().code, ErrorCode::NotFound);
    }
}
