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
