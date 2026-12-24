//! Runtime snapshot, doctor report, and diagnostics export domain types.

use serde::{Deserialize, Serialize};

use super::CommandDiagnostics;

/// The runtime snapshot wire shape this Core build understands.
///
/// This mirrors the Host's `SNAPSHOT_SCHEMA_VERSION`. Core validates the field
/// it receives instead of decoding an unknown shape into its own defaults.
pub const RUNTIME_SNAPSHOT_SCHEMA_VERSION: u32 = 2;

/// One canonical, display-safe snapshot of the Host runtime.
///
/// This is the Host's own diagnostics view, not a client reconstruction: Core
/// decodes the exact document the Host serves and never probes sources,
/// directories or connections to fill its fields. The state fields stay as
/// strings so a newer Host can add a state without making an older doctor
/// unable to read every other section. The document's `schema_version` must
/// equal [`RUNTIME_SNAPSHOT_SCHEMA_VERSION`]; a different shape is a protocol
/// incompatibility, not a usable snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeSnapshot {
    pub schema_version: u32,
    pub generated_at_unix_ms: i64,
    #[serde(default)]
    pub connected_clients: u64,
    #[serde(default)]
    pub started_at_unix_ms: i64,
    pub build: RuntimeBuild,
    pub cloud: RuntimeCloud,
    #[serde(default)]
    pub sources: Vec<RuntimeSource>,
    #[serde(default)]
    pub channels: Vec<RuntimeChannel>,
    #[serde(default)]
    pub watches: Vec<RuntimeWatch>,
    #[serde(default)]
    pub recent_errors: Vec<RuntimeError>,
}

impl RuntimeSnapshot {
    /// Whole seconds since the Host process started, when the Host sampled it.
    #[must_use]
    pub fn uptime_seconds(&self) -> Option<u64> {
        if self.started_at_unix_ms <= 0 {
            return None;
        }
        let elapsed = self
            .generated_at_unix_ms
            .saturating_sub(self.started_at_unix_ms);
        u64::try_from(elapsed / 1000).ok()
    }

    /// Decode the Host document and redact every free-form field.
    ///
    /// The Host already redacts its snapshot; this is defense in depth for a
    /// remote peer and for a peer running an older or unexpected build. A
    /// document whose `schema_version` is not
    /// [`RUNTIME_SNAPSHOT_SCHEMA_VERSION`] is rejected: decoding an unknown
    /// shape with defaults would silently accept an incompatible diagnostics
    /// contract.
    pub fn from_wire_json(input: &str) -> Result<Self, serde_json::Error> {
        let mut snapshot: Self = serde_json::from_str(input)?;
        if snapshot.schema_version != RUNTIME_SNAPSHOT_SCHEMA_VERSION {
            return Err(<serde_json::Error as serde::de::Error>::custom(format!(
                "unsupported runtime snapshot schema version {}",
                snapshot.schema_version
            )));
        }
        snapshot.redact();
        Ok(snapshot)
    }

    fn redact(&mut self) {
        use crate::diagnostics::redact::redact_text;
        // The build identity is Host-supplied text even though a well-behaved
        // Host fills it from compile-time constants. A foreign or older peer
        // can put a WebSocket URL, an authorization header or a path-shaped
        // secret here, and every captured and exported document includes it.
        self.build.name = redact_text(&self.build.name);
        self.build.version = redact_text(&self.build.version);
        self.build.target = redact_text(&self.build.target);
        self.build.profile = redact_text(&self.build.profile);
        if let Some(git_commit) = self.build.git_commit.as_mut() {
            *git_commit = redact_text(git_commit);
        }
        self.cloud.state = redact_text(&self.cloud.state);
        if let Some(authority) = self.cloud.authority.as_mut() {
            *authority = redact_text(authority);
        }
        if let Some(error) = self.cloud.last_error.as_mut() {
            error.redact();
        }
        for source in &mut self.sources {
            source.product = redact_text(&source.product);
            source.label = redact_text(&source.label);
            source.state = redact_text(&source.state);
            source.status = redact_text(&source.status);
            if let Some(error) = source.last_error.as_mut() {
                error.redact();
            }
        }
        for channel in &mut self.channels {
            channel.id = redact_text(&channel.id);
            channel.source = redact_text(&channel.source);
            channel.state = redact_text(&channel.state);
        }
        for watch in &mut self.watches {
            watch.id = redact_text(&watch.id);
            watch.channel = redact_text(&watch.channel);
            watch.source = redact_text(&watch.source);
            watch.state = redact_text(&watch.state);
        }
        for error in &mut self.recent_errors {
            error.redact();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeBuild {
    pub name: String,
    pub version: String,
    pub target: String,
    pub profile: String,
    #[serde(default)]
    pub git_commit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeCloud {
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<String>,
    #[serde(default)]
    pub reconnects: u64,
    #[serde(default)]
    pub last_ready_unix_ms: Option<i64>,
    #[serde(default)]
    pub last_error: Option<RuntimeError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeSource {
    pub product: String,
    #[serde(rename = "name")]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub conflict: bool,
    #[serde(default)]
    pub sessions: u64,
    #[serde(default)]
    pub clients: u64,
    #[serde(default)]
    pub last_seen_unix_ms: i64,
    pub state: String,
    #[serde(default)]
    pub channels: usize,
    #[serde(default)]
    pub watches: usize,
    #[serde(default)]
    pub last_attached_unix_ms: Option<i64>,
    #[serde(default)]
    pub last_error: Option<RuntimeError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeChannel {
    pub id: String,
    pub source: String,
    pub state: String,
    #[serde(default)]
    pub watches: usize,
    #[serde(default)]
    pub opened_unix_ms: i64,
    #[serde(default)]
    pub last_activity_unix_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeWatch {
    pub id: String,
    pub channel: String,
    pub source: String,
    pub state: String,
    #[serde(default)]
    pub replacements: u64,
    #[serde(default)]
    pub started_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeError {
    pub code: String,
    pub layer: String,
    pub trace_id: String,
    pub message: String,
    #[serde(default)]
    pub at_unix_ms: i64,
}

impl RuntimeError {
    fn redact(&mut self) {
        use crate::diagnostics::redact::redact_text;
        self.code = redact_text(&self.code);
        self.layer = redact_text(&self.layer);
        self.trace_id = redact_text(&self.trace_id);
        self.message = redact_text(&self.message);
    }
}

/// Redacted diagnostic snapshot shown by `whalerein doctor`.
///
/// Local disk facts (the paired Access address and unfinished command counts)
/// are always present. `runtime` is the Host's canonical runtime view, filled
/// only when doctor actually queried the Host; an unfilled value means the
/// capture was taken without a Host query and must be rendered as unavailable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub schema: String,
    pub address: Option<String>,
    pub commands: CommandDiagnostics,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeSnapshot>,
}

/// Local-only association between one report label and a profile-scoped Host.
///
/// `host_ref` is decoration metadata used by an authorized client to resolve a
/// directory name and OS family for display. It is never serialized into the
/// captured `bytes`, `text` or `summary` and must not be logged, exported or
/// shared. The report itself keeps only the anonymous `label`.
#[derive(Clone, PartialEq, Eq)]
pub struct DiagnosticsHost {
    /// Anonymous ordinal label, matching the report's `hosts` order.
    pub label: String,
    /// Local profile-scoped Host identity. Never leaves the client process in
    /// a diagnostic document.
    pub host_ref: String,
    /// In-process connection state captured for this row.
    pub connection_state: String,
}

impl std::fmt::Debug for DiagnosticsHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DiagnosticsHost")
            .field("label", &self.label)
            .field("host_ref", &"<local-only>")
            .field("connection_state", &self.connection_state)
            .finish()
    }
}

/// One immutable redacted diagnostic capture.
///
/// Core builds the document once from allowlisted facts. The preview text, a
/// saved file and a platform share action all consume the same UTF-8 `bytes`;
/// `text` is that exact document decoded, never a separately rendered
/// projection. Only an explicit refresh replaces the capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticsSnapshot {
    /// Version of the captured document.
    pub schema: String,
    /// Safe opaque correlation ID for this capture.
    pub capture_id: String,
    /// Unix milliseconds at which the capture was taken.
    pub capture_time_unix_ms: i64,
    /// Exact UTF-8 report bytes shared by preview, save and share.
    pub bytes: Vec<u8>,
    /// The full report view, decoded from `bytes` without rewriting them.
    pub text: String,
    /// Bounded human summary rendered from `bytes`.
    pub summary: String,
    /// Fields the captured report promises to redact.
    pub redaction_fields: Vec<String>,
    /// Stable code of the most recent retained local failure, when available.
    pub last_failure_code: Option<String>,
    /// Layer of the most recent retained failure event, when the capture keeps
    /// one: the captured document's last `last_failure.events` entry.
    #[serde(default)]
    pub last_failure_layer: Option<String>,
    /// Stage of the most recent retained failure event, when the capture keeps
    /// one: the captured document's last `last_failure.events` entry.
    #[serde(default)]
    pub last_failure_stage: Option<String>,
    /// Core version that produced this capture.
    #[serde(default)]
    pub core_version: String,
    /// Protocol version of the paired instance at capture time, when paired.
    #[serde(default)]
    pub protocol_version: Option<u32>,
    /// Paired Access address carried by the captured report, when known.
    #[serde(default)]
    pub address: Option<String>,
    /// Allowlisted field names declared by the captured manifest.
    #[serde(default)]
    pub fields: Vec<String>,
    /// Local-only label-to-Host mapping. Excluded from the captured document
    /// and from any serialization of this type so it cannot leak into a share.
    #[serde(default, skip)]
    pub hosts: Vec<DiagnosticsHost>,
}

impl DiagnosticsSnapshot {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn full_text(&self) -> &str {
        &self.text
    }
}

/// State of a diagnostic export destination at inspection time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticExportTarget {
    /// Nothing exists at the path; exclusive creation is safe.
    New,
    /// A regular file exists; replacement requires affirmative consent.
    ExistingRegularFile,
}

/// How a captured snapshot may be written to a destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticExportMode {
    /// Exclusive, no-clobber creation. A concurrent file survives.
    CreateNew,
    /// Staged replacement of an explicitly authorized regular file.
    ReplaceExisting,
}

/// Manifest returned before/after a diagnostic export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportManifest {
    pub schema: String,
    pub path: String,
    pub fields: Vec<String>,
    pub redactions: Vec<String>,
    pub bytes: u64,
    /// Correlation ID of the capture whose bytes were written.
    #[serde(default)]
    pub capture_id: String,
    /// Capture time of the bytes that were written.
    #[serde(default)]
    pub capture_time_unix_ms: i64,
}

impl ExportManifest {
    pub fn fields() -> Vec<String> {
        vec![
            "schema".into(),
            "core_version".into(),
            "protocol_version".into(),
            "capture_id".into(),
            "captured_at_unix_ms".into(),
            "report.address".into(),
            "report.commands.non_terminal".into(),
            "report.commands.unknown".into(),
            "report.runtime.schema_version".into(),
            "report.runtime.generated_at_unix_ms".into(),
            "report.runtime.connected_clients".into(),
            "report.runtime.started_at_unix_ms".into(),
            "report.runtime.build.name".into(),
            "report.runtime.build.version".into(),
            "report.runtime.build.target".into(),
            "report.runtime.build.profile".into(),
            "report.runtime.build.git_commit".into(),
            "report.runtime.cloud.state".into(),
            "report.runtime.cloud.reconnects".into(),
            "report.runtime.cloud.last_ready_unix_ms".into(),
            "report.runtime.cloud.last_error".into(),
            "report.runtime.sources".into(),
            "report.runtime.channels".into(),
            "report.runtime.watches".into(),
            "report.runtime.recent_errors".into(),
            "cache_warning".into(),
            "hosts.label".into(),
            "hosts.connection_state".into(),
            "metrics".into(),
            "last_failure.code".into(),
            "last_failure.trace_id".into(),
            "last_failure.recorded_at_unix_ms".into(),
            "last_failure.events".into(),
        ]
    }

    pub fn redactions() -> Vec<String> {
        vec![
            "message content".into(),
            "tool arguments".into(),
            "draft text".into(),
            "private keys".into(),
            "device tokens".into(),
            "pairing tokens".into(),
            "full ciphertext".into(),
            "host and device ids".into(),
            "workspace, authority, and Agent identities".into(),
            "directory names and local host identities".into(),
        ]
    }
}
