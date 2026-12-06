//! WhaleRein Hub adapter for the local DSH App Server.

pub mod adapter;
mod bulk;
pub mod connection;
mod discovery;
mod events;
pub mod installer;
mod paths;
mod protocol;
mod transport;

pub use adapter::{AppServerHealth, AppServerState, DshAdapter, DshConfig};
pub use connection::DshConnection;
pub use installer::InstallOutcome;
pub use whalerein_hub::{AdapterError, AgentAdapter, AgentConnection};

#[cfg(test)]
mod tests;
