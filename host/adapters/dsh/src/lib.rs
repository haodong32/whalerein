//! WhaleRein Hub adapter for the local DSH App Server.
//!
//! This crate owns only the DSH `ProductSpec`, its install hooks and the
//! compatibility surface used by `host/desktop` and the examples. The generic
//! engine lives in `whalerein-hub-app-server`.

mod config;
pub mod spec;

#[cfg(test)]
mod tests;

pub use config::{DshAdapter, DshConfig};
pub use spec::{DSH_SPEC, DSH_SPEC_REF};
pub use whalerein_hub::{AdapterError, AgentAdapter, AgentConnection};
pub use whalerein_hub_app_server::{
    AppServerConnection as DshConnection, AppServerHealth, AppServerState, InstallOutcome,
};
