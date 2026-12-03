//! DSH Web connector.
//!
//! This crate implements the source-neutral [`whalerein_hub::AgentAdapter`]
//! contract against an authorized DSH Web HTTP/WebSocket peer and its thin
//! per-profile bridge plugin.
//!
//! # Boundaries
//!
//! - The adapter speaks only DSH's authorized Web API: the launch-token
//!   `/connect` exchange, unary `POST /api/<endpoint>` RPC and the
//!   `/api/remote.mux` WebSocket stream mux. It never imports or reuses the
//!   legacy Node Host plugin's internals.
//! - The thin bridge plugin is the only component that runs inside DSH. It
//!   announces a same-user local channel, hands over a fresh authenticated Web
//!   peer, and arbitrates tool approvals with DSH's own answerer chain.
//! - Approval decisions travel only through that local channel. The adapter has
//!   no code path that submits an approval through the Web reply RPC.
//!
//! Discovery and installation are side-effect free until an explicit owner
//! action calls [`adapter::DshAdapter::attach`] or the installer methods.

pub mod adapter;
pub mod announce;
pub mod channel;
pub mod connection;
pub mod events;
pub mod installer;
pub mod paths;
pub mod process;
pub mod protocol;
pub mod web;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

pub use adapter::{BridgeHealth, BridgeState, DshAdapter, DshConfig};
pub use connection::{DshConnection, PreviewStream};
pub use events::PreviewEvent;
pub use installer::{InstallOutcome, PluginInstallation, PluginInstaller, UninstallPreview};
pub use whalerein_hub::{AdapterError, AgentAdapter, AgentConnection};
