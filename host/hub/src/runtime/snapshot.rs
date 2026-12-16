//! Canonical, display-safe runtime snapshot.
//!
//! The snapshot is the single serializable view of what this Hub process is
//! doing. It is used by the local owner view, `/debug/state` and diagnostics.
//! It never carries native paths, endpoint descriptors, pairing material,
//! device identifiers or message content.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::observe::redact::redact_text;
use crate::store::Availability;
use crate::util::{now_unix_ms, random_hex};

/// Version of the snapshot wire shape. Bump only for an incompatible change.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 2;

/// One layer that can own a diagnostic error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorLayer {
    Runtime,
    Store,
    Cloud,
    Adapter,
    Router,
    Transport,
    Health,
    Observe,
    Other,
}

impl ErrorLayer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Runtime => "runtime",
            Self::Store => "store",
            Self::Cloud => "cloud",
            Self::Adapter => "adapter",
            Self::Router => "router",
            Self::Transport => "transport",
            Self::Health => "health",
            Self::Observe => "observe",
            Self::Other => "other",
        }
    }
}

impl std::fmt::Display for ErrorLayer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Stable diagnostic record with an opaque trace identifier.
///
/// The message is a short, redacted summary. Callers must never put message
/// contents, prompt text, tool arguments, paths or credentials in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorInfo {
    pub code: String,
    pub layer: ErrorLayer,
    pub trace_id: String,
    pub message: String,
    pub at_unix_ms: i64,
}

/// Snapshot-facing name for a diagnostic record.
pub type RecentError = ErrorInfo;

impl ErrorInfo {
    /// Build a diagnostic record, redacting the summary and minting a trace id
    /// when the caller did not supply one.
    pub fn new(
        code: impl Into<String>,
        layer: ErrorLayer,
        trace_id: Option<impl Into<String>>,
        message: impl Into<String>,
    ) -> Self {
        let trace_id = trace_id
            .map(Into::into)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(new_trace_id);
        Self {
            code: code.into(),
            layer,
            trace_id,
            message: redact_text(&message.into()),
            at_unix_ms: now_unix_ms(),
        }
    }

    /// Override the observation timestamp, primarily for deterministic tests.
    pub fn with_timestamp(mut self, at_unix_ms: i64) -> Self {
        self.at_unix_ms = at_unix_ms;
        self
    }
}

/// Mint an opaque trace id. It carries no authority and no user data.
pub fn new_trace_id() -> String {
    format!("{:016x}{}", now_unix_ms() as u64, random_hex(8))
}

/// Process start sampled once by the first runtime caller.
///
/// The app runtime and the relay router share this value so `/debug/state`,
/// `/metrics` uptime and the Host snapshot report one uptime.
static PROCESS_STARTED_AT: OnceLock<i64> = OnceLock::new();

/// Unix time of the first runtime sample, used as the process start time.
pub fn process_started_at_unix_ms() -> i64 {
    *PROCESS_STARTED_AT.get_or_init(now_unix_ms)
}

/// State of the Cloud enrollment / relay connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudState {
    Disabled,
    Connecting,
    Ready,
    Degraded,
    Stopped,
}

impl CloudState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Connecting => "connecting",
            Self::Ready => "ready",
            Self::Degraded => "degraded",
            Self::Stopped => "stopped",
        }
    }
}

impl std::fmt::Display for CloudState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Cloud status in the snapshot. No credential or WebSocket URL is included.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudStatus {
    pub state: CloudState,
    /// Display-safe authority id, when an authority is selected.
    pub authority: Option<String>,
    pub reconnects: u64,
    pub last_ready_unix_ms: Option<i64>,
    pub last_error: Option<RecentError>,
}

impl Default for CloudStatus {
    fn default() -> Self {
        Self {
            state: CloudState::Disabled,
            authority: None,
            reconnects: 0,
            last_ready_unix_ms: None,
            last_error: None,
        }
    }
}

/// State of one checked source instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceState {
    Attached,
    Connecting,
    Offline,
    Failed,
    Stale,
}

impl SourceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Attached => "attached",
            Self::Connecting => "connecting",
            Self::Offline => "offline",
            Self::Failed => "failed",
            Self::Stale => "stale",
        }
    }
}

impl std::fmt::Display for SourceState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Display-safe projection of one source. `product` is the adapter product key
/// (for example `codex`), never a native path or endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub product: String,
    #[serde(rename = "name")]
    pub label: String,
    pub profile: String,
    pub status: Availability,
    pub conflict: bool,
    pub sessions: u64,
    pub clients: u64,
    pub last_seen_unix_ms: i64,
    pub state: SourceState,
    pub channels: usize,
    pub watches: usize,
    pub last_attached_unix_ms: Option<i64>,
    pub last_error: Option<RecentError>,
}

/// Display state for one catalog row.
///
/// A live adapter connection is `attached`; otherwise the durable availability
/// decides between `offline` and `stale`. The app view and the Host snapshot
/// use this one projection so both surfaces agree.
pub fn source_state(connected: bool, availability: Availability) -> SourceState {
    if connected {
        return SourceState::Attached;
    }
    match availability {
        Availability::Stale => SourceState::Stale,
        Availability::Online | Availability::Offline => SourceState::Offline,
        Availability::Conflict | Availability::IdentityUnstable => SourceState::Failed,
    }
}

/// Source label for channels and watches owned by the Host transport itself.
///
/// A device channel belongs to the WebSocket connection, not to one agent
/// product, so it is attributed to this explicit pseudo-source instead of
/// being looked up under a product key that can never match.
pub const HOST_SOURCE: &str = "host";

/// Count channels per source label.
pub fn channel_counts_by_source(channels: &[ChannelSummary]) -> HashMap<String, usize> {
    counts_by_source(channels.iter().map(|channel| channel.source.as_str()))
}

/// Count watches per source label.
pub fn watch_counts_by_source(watches: &[WatchSummary]) -> HashMap<String, usize> {
    counts_by_source(watches.iter().map(|watch| watch.source.as_str()))
}

/// Project the Host-owned channels and watches as one explicit pseudo-source.
///
/// Every summary carries exactly one source label, so the returned row counts
/// only summaries labelled [`HOST_SOURCE`]. Product rows count their own
/// labels; adding both projections therefore never double counts. The row is
/// absent when the Host owns no live channel or watch.
pub fn host_source_status(
    channels: &[ChannelSummary],
    watches: &[WatchSummary],
) -> Option<SourceStatus> {
    let channel_count = channels
        .iter()
        .filter(|channel| channel.source == HOST_SOURCE && channel.state == ChannelState::Open)
        .count();
    let watch_count = watches
        .iter()
        .filter(|watch| watch.source == HOST_SOURCE && watch.state == WatchState::Active)
        .count();
    if channel_count == 0 && watch_count == 0 {
        return None;
    }
    Some(SourceStatus {
        agent_id: None,
        profile: String::new(),
        status: crate::Availability::Offline,
        conflict: false,
        sessions: 0,
        clients: 0,
        last_seen_unix_ms: 0,
        product: HOST_SOURCE.to_string(),
        label: "Host".to_string(),
        state: SourceState::Attached,
        channels: channel_count,
        watches: watch_count,
        last_attached_unix_ms: None,
        last_error: None,
    })
}

fn counts_by_source<'a>(labels: impl Iterator<Item = &'a str>) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for label in labels {
        *counts.entry(label.to_string()).or_insert(0) += 1;
    }
    counts
}

/// State of one device channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelState {
    Open,
    Closing,
    Closed,
    Failed,
}

impl ChannelState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closing => "closing",
            Self::Closed => "closed",
            Self::Failed => "failed",
        }
    }
}

impl std::fmt::Display for ChannelState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One channel summary. `id` is an opaque Host-local identifier, never a device
/// id or a public session id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelSummary {
    pub id: String,
    pub source: String,
    pub state: ChannelState,
    pub watches: usize,
    pub opened_unix_ms: i64,
    pub last_activity_unix_ms: Option<i64>,
}

/// State of one watch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchState {
    Active,
    Replaced,
    Closed,
    Failed,
}

impl WatchState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Replaced => "replaced",
            Self::Closed => "closed",
            Self::Failed => "failed",
        }
    }
}

impl std::fmt::Display for WatchState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One watch summary. Watch and channel ids are opaque Host-local values and
/// contain no session or device identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchSummary {
    pub id: String,
    pub channel: String,
    pub source: String,
    pub state: WatchState,
    pub replacements: u64,
    pub started_unix_ms: i64,
}

/// Build identity of the running Hub binary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildInfo {
    pub name: String,
    pub version: String,
    pub target: String,
    pub profile: String,
    pub git_commit: Option<String>,
}

impl BuildInfo {
    pub fn current() -> Self {
        Self {
            name: env!("CARGO_PKG_NAME").to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            target: format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
            profile: if cfg!(debug_assertions) {
                "debug".to_string()
            } else {
                "release".to_string()
            },
            git_commit: option_env!("WHALEREIN_GIT_COMMIT")
                .or(option_env!("GIT_COMMIT"))
                .map(str::to_string),
        }
    }
}

impl Default for BuildInfo {
    fn default() -> Self {
        Self::current()
    }
}

/// One canonical serializable snapshot of the Hub runtime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeSnapshot {
    pub schema_version: u32,
    pub generated_at_unix_ms: i64,
    /// Process start time used to derive uptime. Zero means the caller did not
    /// sample it, which keeps older snapshots readable.
    #[serde(default)]
    pub started_at_unix_ms: i64,
    pub build: BuildInfo,
    pub cloud: CloudStatus,
    pub sources: Vec<SourceStatus>,
    #[serde(default)]
    pub connected_clients: usize,
    pub channels: Vec<ChannelSummary>,
    pub watches: Vec<WatchSummary>,
    pub recent_errors: Vec<RecentError>,
}

impl RuntimeSnapshot {
    /// Construct a snapshot at the current time.
    pub fn new(
        build: BuildInfo,
        cloud: CloudStatus,
        sources: Vec<SourceStatus>,
        channels: Vec<ChannelSummary>,
        watches: Vec<WatchSummary>,
        recent_errors: Vec<RecentError>,
    ) -> Self {
        Self::at(
            now_unix_ms(),
            build,
            cloud,
            sources,
            channels,
            watches,
            recent_errors,
        )
    }

    /// Construct a snapshot with an explicit timestamp, for deterministic
    /// tests and for callers that already sampled a clock.
    pub fn at(
        generated_at_unix_ms: i64,
        build: BuildInfo,
        cloud: CloudStatus,
        sources: Vec<SourceStatus>,
        channels: Vec<ChannelSummary>,
        watches: Vec<WatchSummary>,
        recent_errors: Vec<RecentError>,
    ) -> Self {
        Self {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            generated_at_unix_ms,
            started_at_unix_ms: 0,
            build,
            cloud,
            sources,
            connected_clients: 0,
            channels,
            watches,
            recent_errors,
        }
    }

    pub(crate) fn with_connected_clients(mut self, connected_clients: usize) -> Self {
        self.connected_clients = connected_clients;
        self
    }

    /// Attach the process start time sampled by the owner of the runtime.
    pub fn with_started_at(mut self, started_at_unix_ms: i64) -> Self {
        self.started_at_unix_ms = started_at_unix_ms;
        self
    }

    /// Whole seconds since the runtime started, when the owner sampled it.
    pub fn uptime_seconds(&self) -> Option<u64> {
        if self.started_at_unix_ms <= 0 {
            return None;
        }
        let elapsed = self
            .generated_at_unix_ms
            .saturating_sub(self.started_at_unix_ms);
        u64::try_from(elapsed / 1000).ok()
    }

    pub(crate) fn diagnostics(mut self) -> Self {
        self.cloud.authority = None;
        for source in &mut self.sources {
            source.agent_id = None;
            source.label = source.product.clone();
            source.profile.clear();
        }
        self.with_anonymous_channels()
    }

    pub(crate) fn with_anonymous_channels(mut self) -> Self {
        let aliases: HashMap<_, _> = self
            .channels
            .iter()
            .enumerate()
            .map(|(index, channel)| (channel.id.clone(), format!("channel-{}", index + 1)))
            .collect();
        for (index, watch) in self.watches.iter_mut().enumerate() {
            watch.channel = aliases.get(&watch.channel).cloned().unwrap_or_default();
            watch.id = format!("watch-{}", index + 1);
        }
        for channel in &mut self.channels {
            if let Some(label) = aliases.get(&channel.id) {
                channel.id.clone_from(label);
            }
        }
        self
    }

    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn from_json(input: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(input)
    }

    /// Number of currently open channels.
    pub fn open_channels(&self) -> usize {
        self.channels
            .iter()
            .filter(|channel| channel.state == ChannelState::Open)
            .count()
    }

    /// Number of currently active watches.
    pub fn active_watches(&self) -> usize {
        self.watches
            .iter()
            .filter(|watch| watch.state == WatchState::Active)
            .count()
    }
}

impl Default for RuntimeSnapshot {
    fn default() -> Self {
        Self::at(
            now_unix_ms(),
            BuildInfo::current(),
            CloudStatus::default(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot() -> RuntimeSnapshot {
        let error = ErrorInfo::new(
            "store_write_failed",
            ErrorLayer::Store,
            Some("trace-abc"),
            "disk write failed password=hunter2",
        )
        .with_timestamp(1_700_000_000_123);

        RuntimeSnapshot::at(
            1_700_000_001_000,
            BuildInfo {
                name: "whalerein-hub".to_string(),
                version: "0.1.0".to_string(),
                target: "aarch64-macos".to_string(),
                profile: "debug".to_string(),
                git_commit: Some("deadbeef".to_string()),
            },
            CloudStatus {
                state: CloudState::Ready,
                authority: Some("cloud:workspace:region".to_string()),
                reconnects: 3,
                last_ready_unix_ms: Some(1_700_000_000_000),
                last_error: None,
            },
            vec![SourceStatus {
                agent_id: None,
                profile: String::new(),
                status: crate::Availability::Offline,
                conflict: false,
                sessions: 0,
                clients: 0,
                last_seen_unix_ms: 0,
                product: "codex".to_string(),
                label: "Work".to_string(),
                state: SourceState::Attached,
                channels: 1,
                watches: 2,
                last_attached_unix_ms: Some(1_699_999_000_000),
                last_error: None,
            }],
            vec![ChannelSummary {
                id: "channel-1".to_string(),
                source: "codex".to_string(),
                state: ChannelState::Open,
                watches: 2,
                opened_unix_ms: 1_699_999_500_000,
                last_activity_unix_ms: Some(1_700_000_000_500),
            }],
            vec![WatchSummary {
                id: "watch-1".to_string(),
                channel: "channel-1".to_string(),
                source: "codex".to_string(),
                state: WatchState::Active,
                replacements: 1,
                started_unix_ms: 1_699_999_600_000,
            }],
            vec![error],
        )
    }

    #[test]
    fn snapshot_round_trips_through_json() {
        let snapshot = sample_snapshot();
        let json = snapshot.to_json().expect("snapshot serializes");
        let decoded = RuntimeSnapshot::from_json(&json).expect("snapshot deserializes");
        assert_eq!(snapshot, decoded);
        assert_eq!(decoded.schema_version, SNAPSHOT_SCHEMA_VERSION);
        assert_eq!(decoded.open_channels(), 1);
        assert_eq!(decoded.active_watches(), 1);
        assert!(!json.contains("hunter2"));
        assert!(json.contains("\"trace_id\":\"trace-abc\""));
        assert!(json.contains("\"layer\":\"store\""));
    }

    #[test]
    fn diagnostic_error_redacts_and_mints_trace_ids() {
        let first = ErrorInfo::new(
            "adapter_attach_failed",
            ErrorLayer::Adapter,
            None::<String>,
            "attach failed Authorization: Bearer top-secret",
        );
        let second = ErrorInfo::new(
            "adapter_attach_failed",
            ErrorLayer::Adapter,
            None::<String>,
            "attach failed",
        );
        assert_eq!(first.trace_id.len(), 32);
        assert!(first
            .trace_id
            .chars()
            .all(|value| value.is_ascii_hexdigit()));
        assert_ne!(first.trace_id, second.trace_id);
        assert!(!first.message.contains("top-secret"));
    }

    #[test]
    fn empty_trace_ids_are_replaced() {
        let error = ErrorInfo::new("code", ErrorLayer::Runtime, Some("   "), "summary");
        assert!(!error.trace_id.trim().is_empty());
    }

    #[test]
    fn uptime_comes_from_the_owner_sampled_start_time() {
        let snapshot = sample_snapshot().with_started_at(1_699_999_001_000);
        assert_eq!(snapshot.started_at_unix_ms, 1_699_999_001_000);
        assert_eq!(snapshot.uptime_seconds(), Some(1_000));

        let unsampled = sample_snapshot();
        assert_eq!(unsampled.started_at_unix_ms, 0);
        assert_eq!(unsampled.uptime_seconds(), None);
    }

    #[test]
    fn process_start_is_sampled_once_for_every_surface() {
        let first = process_started_at_unix_ms();
        assert!(first > 0);
        assert_eq!(process_started_at_unix_ms(), first);
    }

    #[test]
    fn a_live_connection_wins_over_stale_availability() {
        assert_eq!(
            source_state(true, Availability::Offline),
            SourceState::Attached
        );
        assert_eq!(
            source_state(false, Availability::Online),
            SourceState::Offline
        );
        assert_eq!(
            source_state(false, Availability::Offline),
            SourceState::Offline
        );
        assert_eq!(source_state(false, Availability::Stale), SourceState::Stale);
    }

    #[test]
    fn source_counts_group_summaries_by_label() {
        let snapshot = sample_snapshot();
        assert_eq!(
            channel_counts_by_source(&snapshot.channels)
                .get("codex")
                .copied(),
            Some(1)
        );
        assert_eq!(
            watch_counts_by_source(&snapshot.watches)
                .get("codex")
                .copied(),
            Some(1)
        );
        assert!(channel_counts_by_source(&[]).is_empty());
        assert!(watch_counts_by_source(&[]).is_empty());
    }

    #[test]
    fn snapshot_wire_names_are_stable_for_every_display_enum() {
        for (layer, wire) in [
            (ErrorLayer::Runtime, "runtime"),
            (ErrorLayer::Store, "store"),
            (ErrorLayer::Cloud, "cloud"),
            (ErrorLayer::Adapter, "adapter"),
            (ErrorLayer::Router, "router"),
            (ErrorLayer::Transport, "transport"),
            (ErrorLayer::Health, "health"),
            (ErrorLayer::Observe, "observe"),
            (ErrorLayer::Other, "other"),
        ] {
            assert_eq!(layer.as_str(), wire);
            assert_eq!(layer.to_string(), wire);
            assert_eq!(serde_json::to_value(layer).unwrap(), wire);
        }
        for (state, wire) in [
            (CloudState::Disabled, "disabled"),
            (CloudState::Connecting, "connecting"),
            (CloudState::Ready, "ready"),
            (CloudState::Degraded, "degraded"),
            (CloudState::Stopped, "stopped"),
        ] {
            assert_eq!(state.as_str(), wire);
            assert_eq!(state.to_string(), wire);
            assert_eq!(serde_json::to_value(state).unwrap(), wire);
        }
        for (state, wire) in [
            (SourceState::Attached, "attached"),
            (SourceState::Connecting, "connecting"),
            (SourceState::Offline, "offline"),
            (SourceState::Failed, "failed"),
            (SourceState::Stale, "stale"),
        ] {
            assert_eq!(state.as_str(), wire);
            assert_eq!(state.to_string(), wire);
            assert_eq!(serde_json::to_value(state).unwrap(), wire);
        }
        for (state, wire) in [
            (ChannelState::Open, "open"),
            (ChannelState::Closing, "closing"),
            (ChannelState::Closed, "closed"),
            (ChannelState::Failed, "failed"),
        ] {
            assert_eq!(state.as_str(), wire);
            assert_eq!(state.to_string(), wire);
            assert_eq!(serde_json::to_value(state).unwrap(), wire);
        }
        for (state, wire) in [
            (WatchState::Active, "active"),
            (WatchState::Replaced, "replaced"),
            (WatchState::Closed, "closed"),
            (WatchState::Failed, "failed"),
        ] {
            assert_eq!(state.as_str(), wire);
            assert_eq!(state.to_string(), wire);
            assert_eq!(serde_json::to_value(state).unwrap(), wire);
        }
    }

    #[test]
    fn a_new_snapshot_starts_at_schema_two_with_no_sampled_start() {
        let snapshot = RuntimeSnapshot::new(
            BuildInfo::current(),
            CloudStatus::default(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .with_connected_clients(2);
        assert_eq!(snapshot.schema_version, SNAPSHOT_SCHEMA_VERSION);
        assert!(snapshot.generated_at_unix_ms > 0);
        assert_eq!(snapshot.started_at_unix_ms, 0);
        assert_eq!(snapshot.connected_clients, 2);
        assert_eq!(BuildInfo::default(), BuildInfo::current());
    }

    #[test]
    fn conflicting_and_unstable_availability_project_as_failed() {
        assert_eq!(
            source_state(false, Availability::Conflict),
            SourceState::Failed
        );
        assert_eq!(
            source_state(false, Availability::IdentityUnstable),
            SourceState::Failed
        );
    }

    #[test]
    fn only_open_channels_and_active_watches_form_the_host_source_row() {
        let channel = ChannelSummary {
            id: "channel-1".into(),
            source: HOST_SOURCE.into(),
            state: ChannelState::Open,
            watches: 1,
            opened_unix_ms: 1,
            last_activity_unix_ms: None,
        };
        let watch = WatchSummary {
            id: "watch-1".into(),
            channel: "channel-1".into(),
            source: HOST_SOURCE.into(),
            state: WatchState::Active,
            replacements: 0,
            started_unix_ms: 1,
        };
        let row = host_source_status(std::slice::from_ref(&channel), std::slice::from_ref(&watch))
            .expect("the host owns one live channel and watch");
        assert_eq!(row.product, HOST_SOURCE);
        assert_eq!(row.channels, 1);
        assert_eq!(row.watches, 1);
        assert_eq!(row.sessions, 0);
        assert!(host_source_status(&[], &[]).is_none());
        let closed = ChannelSummary {
            state: ChannelState::Closed,
            ..channel
        };
        let replaced = WatchSummary {
            state: WatchState::Replaced,
            ..watch
        };
        assert!(host_source_status(&[closed], &[replaced]).is_none());
    }
}
