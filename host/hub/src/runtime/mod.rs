//! Host runtime ownership.
//!
//! The runtime module owns state that outlives a single request. Transport
//! request handling delegates lifecycle decisions here instead of editing
//! shared maps itself, and the snapshot module builds the display-safe view
//! used by health and diagnostics.

pub(crate) mod channel;
pub mod snapshot;

pub use snapshot::{
    channel_counts_by_source, host_source_status, new_trace_id, process_started_at_unix_ms,
    source_state, watch_counts_by_source, BuildInfo, ChannelState, ChannelSummary, CloudState,
    CloudStatus, ErrorInfo, ErrorLayer, RecentError, RuntimeSnapshot, SourceState, SourceStatus,
    WatchState, WatchSummary, HOST_SOURCE, SNAPSHOT_SCHEMA_VERSION,
};
