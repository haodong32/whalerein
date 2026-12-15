//! The secret-storage boundary, re-exported from the shared Cloud account crate.
//!
//! Core, the desktop app and future clients share one implementation of the
//! trait, the file store and the OS-keyring store so credential handling cannot
//! drift between clients. Key names stay here because they encode Core's device
//! identity.

pub use whalerein_cloud_account::secrets::*;
