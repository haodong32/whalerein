//! UniFFI export shell for the mobile clients.
//!
//! Everything this module exports is a projection of plain Rust in
//! [`crate::app_config`] and [`crate::app_state`]. It is compiled only with the
//! `ffi` feature, which the `whalerein-mobile` crate enables, and it belongs to
//! the crate-root `WhaleReinAppState` UniFFI component so both generated Swift
//! files and Kotlin packages share one archive.

mod app_config;
mod controller;
mod diagnostics;
mod error;
mod runtime;
mod secret;

pub use app_config::{
    app_config_bootstrap, app_config_read, app_config_remove_ca, app_config_remove_cloud_ca,
    app_config_remove_instance, app_config_save_instance, app_config_set_active,
    app_config_set_reasoning_visible, app_config_validate_instance,
};
pub use controller::{AppStateObserver, MobileAppController};
pub use diagnostics::{CoreDiagnosticSink, DiagnosticContext, DiagnosticEventView};
pub use error::FfiError;
pub use secret::{MemorySecretStore, SecretStore, SecretStoreError};
