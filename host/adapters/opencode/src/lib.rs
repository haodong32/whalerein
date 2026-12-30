//! WhaleRein Hub adapter for the OpenCode App Server plugin.
//!
//! The crate is intentionally thin: the generic engine lives in
//! `whalerein-hub-app-server`, while the OpenCode `ProductSpec` (file-copy
//! install, config-directory home, platform/binary gate and capability map)
//! lives in [`spec`]. Hub Desktop constructs the adapter with [`config`] and
//! talks to it through the re-exported generic types.

mod config;
pub mod spec;

#[cfg(test)]
mod tests;

pub use config::config;
pub use spec::{OPENCODE_SPEC, OPENCODE_SPEC_REF};
pub use whalerein_hub::{AdapterError, AgentAdapter, AgentConnection};
pub use whalerein_hub_app_server::{
    AppServerAdapter as OpencodeAdapter, AppServerConfig, AppServerHealth, AppServerState,
    InstallOutcome,
};
