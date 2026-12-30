//! Core orchestration: lifecycle, pairing, snapshot queries, commands, sync
//! and diagnostics. CLI calls this type only.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use url::Url;
use whalerein_proto::{
    ApprovalDecision, GetApproval, GetSession, Interrupt, ListModels, ListSessions, ListSources,
    RequestPayload, ResolveApproval, ResponsePayload, SendMessage,
};

use super::config::{ConfigStore, PersistedConfig};
use super::error::{CoreError, CoreResult};
use super::instance::{ClientConfig, ClientService, Instance, InstanceSecrets};
use super::types::{
    ApprovalInfo, CommandHandle, CreateSessionInput, DeliveryMode, HostCapabilities, HostInfo,
    InvitationPreflight, LifecycleReceipt, ModelCatalog, OnlineStatus, PairingOutcome,
    PairingPrompt, PendingCommand, PendingQueue, PendingQueueAction, QuestionAnswer,
    QuestionBatchInfo, QuestionPageInfo, QuestionPhase, RevocationOutcome, RevocationRetention,
    RuntimeSnapshot, SessionInventoryRequest, SessionList, SessionListRequest, SessionModel,
    SessionSummary, SourceCatalog, SourceInstance,
};
use crate::access::{AccessClient, HostDirectoryPreview, WsSettings};
use crate::api::{Cancellation, ConnectionSnapshot};
use crate::cache::Cache;
use crate::commands::CommandService;
use crate::diagnostics;
use crate::diagnostics::journal::{DiagnosticContext, DiagnosticKind, DiagnosticSink, Diagnostics};
use crate::observation::bench::{BenchEvent, CommandOutcome, CommandStage, TokenDomain};
use crate::pairing::{default_capabilities, parse_pairing_uri, PairingDecision, PairingInitiator};
use crate::runtime::channel::{
    ensure_channel_after_on, ensure_channel_on, require_payload_capability,
};
use crate::runtime::{ConnectionState, Runtime};
use crate::security::{keys, load_device_token, load_or_create_cache_key, SecretStore};
use crate::session::SessionKey;
use crate::sync::SyncService;

mod account_session;
pub(crate) mod attachment_cache;
pub(super) mod cloud_pairing;
mod diagnostic_capture;
use diagnostic_capture::DiagnosticCapture;
mod account;
mod lifecycle;
mod messaging;
mod models;
mod pairing;
mod push;
mod remote_fs;
pub(crate) mod revoked_commands;
mod sessions;

/// Internal options for selecting storage and credentials.
#[derive(Clone)]
pub struct CoreOptions {
    pub data_dir: PathBuf,
    pub secrets: Arc<dyn SecretStore>,
}

impl std::fmt::Debug for CoreOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreOptions")
            .field("data_dir", &self.data_dir)
            .finish_non_exhaustive()
    }
}

/// Fork result for callers that present the child location.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ForkOutcome {
    pub handle: CommandHandle,
    /// Confirmed child working directory, when the child summary was readable.
    pub working_directory: Option<String>,
    /// Why the directory could not be resolved; the fork itself still
    /// succeeded and must not be retried or deleted.
    pub working_directory_error: Option<String>,
}

/// Whether a Host path is absolute under either POSIX or Windows rules.
///
/// The value is interpreted on the Host, so the local platform must not decide
/// its validity. Accept both absolute forms and reject clearly relative paths.
fn is_absolute_host_path(value: &str) -> bool {
    if value.starts_with('/') || value.starts_with("\\\\") {
        return true;
    }
    let mut chars = value.chars();
    matches!(
        (chars.next(), chars.next(), chars.next()),
        (Some(drive), Some(':'), Some('/' | '\\')) if drive.is_ascii_alphabetic()
    )
}

/// Bounded, secret-free candidate Host list for an ambiguous approval choice.
/// Mirrors the session-routing ambiguity message so the CLI can render an
/// actionable `--host` choice without dumping every Host.
#[cfg(test)]
fn bounded_approval_host_candidates(hosts: &[HostInfo]) -> String {
    const MAX_HOSTS: usize = 8;
    const MAX_HOST_CHARS: usize = 48;
    let mut shown = hosts
        .iter()
        .take(MAX_HOSTS)
        .map(|host| {
            host.host_id
                .chars()
                .take(MAX_HOST_CHARS)
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(", ");
    if hosts.len() > MAX_HOSTS {
        shown.push_str(&format!(" and {} more", hosts.len() - MAX_HOSTS));
    }
    shown
}

/// Convert a Core question phase to its wire value for a guarded answer.
fn wire_question_phase(phase: QuestionPhase) -> i32 {
    match phase {
        QuestionPhase::Open => whalerein_proto::QuestionPhase::QuestionOpen as i32,
        QuestionPhase::Continued => whalerein_proto::QuestionPhase::QuestionContinued as i32,
        QuestionPhase::Settled => whalerein_proto::QuestionPhase::QuestionSettled as i32,
        QuestionPhase::ReplyQueued => whalerein_proto::QuestionPhase::QuestionReplyQueued as i32,
    }
}

/// Per-profile node-quality probe gate.
///
/// The cooldown and the single-flight bit belong to one profile, not to the
/// process: two accounts, environments or test instances must not consume each
/// other's probe window. `begin` checks and marks both under one compare-and-set
/// before any candidate is fetched or probed.
pub(super) struct NodeProbeState {
    last_ms: std::sync::atomic::AtomicU64,
    in_flight: AtomicBool,
}

pub(super) const NODE_PROBE_COOLDOWN_MS: u64 = 30 * 60 * 1000;

pub(super) struct NodeProbeGuard<'a> {
    state: &'a NodeProbeState,
}

impl NodeProbeState {
    pub(super) fn new() -> Self {
        Self {
            last_ms: std::sync::atomic::AtomicU64::new(0),
            in_flight: AtomicBool::new(false),
        }
    }

    /// Acquire the single-flight gate. `None` means a probe already finished
    /// inside the cooldown window or another probe for this profile is running.
    pub(super) fn begin(&self, force: bool) -> Option<NodeProbeGuard<'_>> {
        if !force && self.in_cooldown() {
            return None;
        }
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return None;
        }
        // Re-check after winning the gate: a concurrent probe that finished
        // between the first check and the CAS must not be repeated.
        if !force && self.in_cooldown() {
            self.in_flight.store(false, Ordering::Release);
            return None;
        }
        Some(NodeProbeGuard { state: self })
    }

    /// Reset the cooldown on logout or account/environment switch so the new
    /// account reports RTT promptly.
    pub(super) fn reset(&self) {
        self.last_ms.store(0, Ordering::Release);
    }

    fn in_cooldown(&self) -> bool {
        let last = self.last_ms.load(Ordering::Acquire);
        last > 0 && now_ms().saturating_sub(last) < NODE_PROBE_COOLDOWN_MS
    }
}

impl NodeProbeGuard<'_> {
    /// Record the cooldown instant only after a completed probe round.
    pub(super) fn mark_reported(&self) {
        self.state.last_ms.store(now_ms(), Ordering::Release);
    }
}

impl Drop for NodeProbeGuard<'_> {
    fn drop(&mut self) {
        self.state.in_flight.store(false, Ordering::Release);
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Shared `reqwest::Client` instances built once per trust configuration so
/// Account and Access requests reuse TCP/HTTP2 connections and TLS sessions.
#[derive(Clone)]
pub(super) struct HttpClientPool {
    pub(super) ca_pem: Option<Vec<u8>>,
    pub(super) platform_roots: Option<Vec<u8>>,
    pub(super) account: reqwest::Client,
    pub(super) access: reqwest::Client,
    pub(super) provider: reqwest::Client,
}

/// Cache key for one shared rustls client configuration.
#[derive(Clone, PartialEq, Eq, Hash)]
struct TlsConfigKey {
    ca_pem: Option<Vec<u8>>,
    platform_roots: Option<Vec<u8>>,
    provider: bool,
}

#[derive(Clone)]
pub struct Core {
    options: CoreOptions,
    pub(crate) config: Arc<RwLock<Option<PersistedConfig>>>,
    pub(crate) runtime: Arc<Runtime>,
    pub(crate) diagnostics: Arc<Diagnostics>,
    /// The one immutable redacted capture consumed by preview, save and share.
    diagnostic_capture: Arc<Mutex<Option<DiagnosticCapture>>>,
    #[cfg(any(test, feature = "test-support"))]
    fail_diagnostic_capture: Arc<AtomicBool>,
    identity: Arc<Mutex<Option<Arc<crate::security::device::DeviceIdentity>>>>,
    identity_init: Arc<Mutex<()>>,
    cache: Arc<Mutex<Option<Arc<Cache>>>>,
    /// Recoverable directory for verified attachment copies. `None` keeps the
    /// attachment state in memory only (CLI, single-shot callers).
    attachment_cache_dir: Option<PathBuf>,
    pub(crate) watch_active: Arc<AtomicBool>,
    /// One device connection per Host, independent of any session.
    connections: Arc<crate::connection::HostConnections>,
    pub(crate) attachments: Arc<crate::attachments::Downloads>,
    /// Latest `SourceCatalog` per Host. The catalog is authority-scoped and
    /// keyed by Host plus its advertised visibility generation; an older
    /// generation can never roll a newer cached view back.
    source_catalogs: Arc<Mutex<std::collections::HashMap<String, SourceCatalog>>>,
    /// Cloud-signed authorities already fetched for a Host, keyed by App session
    /// and Host. Each entry retains the exact signed bytes and the renewal
    /// instant so a new channel can carry them in message 1 without another
    /// Central round trip.
    authority_deliveries: Arc<Mutex<std::collections::HashMap<String, messaging::CachedAuthority>>>,
    /// App-session/Host pairs with a background authority renewal in flight.
    authority_renewals: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Test-only count of background authority renewal tasks actually spawned,
    /// so single-flight coalescing is observable rather than inferred.
    #[cfg(test)]
    authority_renewal_spawns: Arc<std::sync::atomic::AtomicUsize>,
    /// Per-`(session_id, host_id)` async gate serializing authority mint+relay
    /// so concurrent callers coalesce instead of racing duplicate authorities.
    authority_delivery_locks:
        Arc<Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    instance: Option<Arc<Instance>>,
    /// Platform anchors supplied as data by a client that must extract them
    /// from a store Rust cannot enumerate. System mode uses them instead of
    /// rediscovering the store through a process-global path.
    platform_roots: Option<Arc<Vec<u8>>>,
    http_pool: Arc<Mutex<Option<HttpClientPool>>>,
    /// Shared `rustls::ClientConfig` per trust configuration, so reqwest and
    /// every WebSocket reconnect reuse one in-memory TLS session cache.
    tls_configs: Arc<Mutex<std::collections::HashMap<TlsConfigKey, Arc<rustls::ClientConfig>>>>,
    /// Test-only count of rebuilt HTTP pools, so invalidation is observable
    /// rather than inferred from a transport side effect.
    #[cfg(test)]
    pub(super) http_pool_builds: Arc<std::sync::atomic::AtomicUsize>,
    regional_renewal_lock: Arc<tokio::sync::Mutex<()>>,
    regional_renewal_in_flight: Arc<AtomicBool>,
    /// Per-profile node-quality probe cooldown and single-flight gate.
    node_probe: Arc<NodeProbeState>,
    #[cfg(all(test, unix))]
    fail_waiting_marker: Arc<AtomicBool>,
    /// Test-only compatibility mode for fixtures written against the retired
    /// HTTP query lane. Production always injects the shared connection owner;
    /// focused epoch-6 tests call `use_ws_queries` to exercise the real lane.
    #[cfg(test)]
    legacy_http_queries: Arc<AtomicBool>,
    /// Test-only shortening of the advisory directory read bound.
    #[cfg(test)]
    directory_timeout: Arc<Mutex<Option<Duration>>>,
}

#[cfg(test)]
mod authority_tests;
#[cfg(test)]
mod cloud_session_tests;
#[cfg(test)]
mod test_support;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod coverage_tests;

#[cfg(test)]
mod facade_tests;

#[cfg(test)]
mod queue_tests;

#[cfg(test)]
mod cache_tests;

#[cfg(test)]
mod routing_tests;

#[cfg(test)]
mod session_tests;

#[cfg(test)]
mod draft_tests;

#[cfg(test)]
mod command_recovery_tests;

#[cfg(test)]
mod pairing_tests;

#[cfg(test)]
mod diagnostics_tests;

#[cfg(test)]
mod approval_revocation_tests;

#[cfg(test)]
#[path = "tail_tests.rs"]
mod tail_tests;

#[path = "watch.rs"]
pub(crate) mod watch;

mod operation;
pub use operation::{
    AccountState, ClientStatus, DeviceAccess, SendFollowUp, SendOperation, SendReply,
};
mod pairing_recovery;

#[path = "wait.rs"]
mod wait;
