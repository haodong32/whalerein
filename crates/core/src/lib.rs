//! WhaleRein client core.
//!
//! The client interface lives in [`api`], [`app_config`], [`app_state`],
//! [`conversation`] and [`history`]; other modules are internal implementation
//! details. Clients provide a `SecretStore` and can receive redacted events
//! through a `DiagnosticSink`. The `ffi` feature adds the UniFFI export shell
//! the mobile apps link.

mod access;
mod account;
pub mod api;
pub mod app_config;
pub mod app_state;
mod cache;
mod commands;
mod configuration;
mod connection;
mod diagnostics;
mod drafts;
#[cfg(feature = "ffi")]
pub mod ffi;
mod observation;
mod pairing;
#[cfg(test)]
mod profiles;
pub mod route;
mod runtime;
mod security;
mod session;
mod sync;

pub(crate) mod util;

pub use api::{Core, CoreError, MemorySecretStore, SecretError, SecretStore};
pub use app_state::*;

// UniFFI scaffolding for the app-state projection component.
//
// The mobile bindings crate re-uses these records directly instead of
// mirroring them, so both components share one archive and XCFramework.
// This lives at the crate root because the generated derives reference
// `crate::UniFfiTag`.
#[cfg(feature = "ffi")]
uniffi::setup_scaffolding!("WhaleReinAppState");

#[cfg(test)]
pub use api::{CoreOptions, Profiles};

pub mod attachments;
pub mod conversation;
pub mod history;

/// Low-level protocol drivers for repository tests; not a client interface.
#[cfg(feature = "protocol-testing")]
pub mod testing {
    pub use crate::access::{DeviceMqttClient, MqttConnectionEvent, MqttSettings};
}
