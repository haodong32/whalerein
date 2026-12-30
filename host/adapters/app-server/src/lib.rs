//! Product-agnostic WhaleRein Hub adapter engine for local App Server agents.
//!
//! A product crate supplies a static [`ProductSpec`] and its install hooks; this
//! crate owns discovery, transport, the wire v1 protocol DTOs and the generic
//! `AgentAdapter`/`AgentConnection` implementation.

pub mod adapter;
mod bulk;
pub mod connection;
mod discovery;
pub mod installer;
mod paths;
mod protocol;
pub mod spec;
mod transport;

pub use adapter::{AppServerAdapter, AppServerConfig, AppServerHealth, AppServerState};
pub use connection::AppServerConnection;
pub use installer::{InstallOutcome, InstalledFilePlugin};
pub use spec::{
    BundleLayout, FileInstallSpec, InstallHooks, InstallStrategy, ProductInstallerSpec,
    ProductSpec, SetupCandidate,
};
pub use whalerein_hub::{AdapterError, AgentAdapter, AgentConnection};

pub use paths::RUN_DIR_ENV;

#[cfg(test)]
mod tests;
