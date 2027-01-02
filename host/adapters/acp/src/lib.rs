//! WhaleRein Hub connector for stdio Agent Client Protocol (ACP) agents.
//!
//! One crate, one product: a 1:1 ACP adapter that lazily spawns exactly one
//! agent child (`agy acp` for Antigravity, or any owner-configured ACP agent)
//! and speaks JSON-RPC 2.0 with newline-delimited framing over its stdio.
//!
//! Design decisions worth keeping:
//!
//! - **1:1, never 1:N.** The agent multiplexes sessions over one ACP stream.
//!   The Hub never proxies ACP and never spawns a process per session.
//! - **Lazy start.** `discover()` is read-only and reports `live: false`;
//!   `attach()` is the only place a process starts, and the Hub's switch owns
//!   that lifetime. `kill_on_drop(true)` reaps the child when the Hub lets go.
//! - **No silent emulation.** ACP has no fork, queue or attachment verbs and
//!   the adapter advertises none of them; every unimplemented command returns
//!   `Unsupported` instead of a fabricated result.
//! - **Deterministic identity.** A message id is `acp-msg:<session>:<ordinal>`
//!   both when `Send` commits it and when `session/load` replays it, so a
//!   reconnect never renames a bubble.
//!
//! See `docs/architecture/acp-adapter.md`.

pub mod approval;
pub mod connection;
pub mod history;
pub mod protocol;
pub mod registry;
pub mod transport;

#[cfg(test)]
mod tests;

pub use whalerein_hub::adapter::*;
pub use whalerein_hub::types::*;
pub use whalerein_hub::{adapter, types};

pub use registry::{AcpAgentEntry, AntigravityProbe, RegistryError};

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest as _, Sha256};

use crate::connection::{capabilities_for, source_features, AcpConnection, ConnectionConfig};
use crate::protocol::{
    self as acp_protocol, method, AgentCapabilities, InitializeResult, PRODUCT_KEY,
    PROTOCOL_VERSION,
};
use crate::registry::DiscoveryConfig;
use crate::transport::{Incoming, RpcClient};

/// How long the adapter waits for an agent to answer one ordinary request.
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a fresh child may take to answer `initialize`.
const DEFAULT_LAUNCH_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a `session/load` replay may take. A long conversation replays
/// frame by frame, so this is wider than an ordinary request.
const DEFAULT_LOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// Process-wide nonce counter. Combined with the wall clock it makes every
/// incarnation distinct without pulling in an RNG dependency.
static INCARNATION_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Adapter configuration.
#[derive(Clone, Debug)]
pub struct AcpConfig {
    /// Hub data directory. `<data-dir>/acp-agents.json` is read when present.
    pub data_dir: Option<PathBuf>,
    /// Explicit agent configuration file, overriding [`Self::data_dir`].
    pub agents_file: Option<PathBuf>,
    /// Explicit entries. When non-empty they replace discovery entirely, which
    /// is how tests and embedding builds pin an exact agent.
    pub entries: Vec<AcpAgentEntry>,
    /// Environment inputs used to locate Antigravity.
    pub probe: AntigravityProbe,
    /// Default working directory for `session/new` when a request has none.
    pub cwd: Option<PathBuf>,
    /// Owner-facing product label.
    pub label: String,
    pub request_timeout: Duration,
    pub launch_timeout: Duration,
    pub load_timeout: Duration,
    /// `None` waits for an agent turn without a deadline.
    pub prompt_timeout: Option<Duration>,
    pub approval_ttl: Duration,
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            data_dir: None,
            agents_file: None,
            entries: Vec::new(),
            probe: AntigravityProbe::from_env(),
            cwd: None,
            label: "ACP".into(),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            launch_timeout: DEFAULT_LAUNCH_TIMEOUT,
            load_timeout: DEFAULT_LOAD_TIMEOUT,
            prompt_timeout: None,
            approval_ttl: crate::approval::DEFAULT_APPROVAL_TTL,
        }
    }
}

/// ACP product adapter. One instance serves every configured ACP agent; each
/// attachment owns its own child process.
pub struct AcpAdapter {
    config: AcpConfig,
    /// Per-registration lazy-launch locks so a slow handshake on one agent
    /// never blocks attaching a different ACP agent, while still preventing
    /// duplicate concurrent launches of the same profile.
    attach_locks: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl AcpAdapter {
    pub fn new(config: AcpConfig) -> Self {
        Self {
            config,
            attach_locks: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn attach_lock_for(&self, registration_key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .attach_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            locks
                .entry(registration_key.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    /// The configured default working directory, if any.
    pub fn default_cwd(&self) -> Option<&std::path::Path> {
        self.config.cwd.as_deref()
    }

    fn discovery(&self) -> DiscoveryConfig {
        DiscoveryConfig {
            probe: self.config.probe.clone(),
            agents_file: self.config.agents_file.clone().or_else(|| {
                self.config
                    .data_dir
                    .as_ref()
                    .map(|dir| registry::agents_file(dir))
            }),
            entries: self.config.entries.clone(),
        }
    }

    /// The agents this device can attach to right now.
    fn entries(&self) -> Result<Vec<AcpAgentEntry>, AdapterError> {
        registry::discover_entries(&self.discovery())
            .map_err(|error| AdapterError::Internal(error.to_string()))
    }

    pub(crate) async fn startup_handshake(
        &self,
        rpc: &Arc<RpcClient>,
        stderr: &crate::transport::StderrTail,
    ) -> Result<InitializeResult, AdapterError> {
        let reply = rpc
            .request_with_timeout(
                method::INITIALIZE,
                acp_protocol::initialize_params(),
                Some(self.config.launch_timeout),
            )
            .await;
        let value = match reply {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => {
                if acp_protocol::is_authentication_error(
                    error.code,
                    &error.message,
                    error.data.as_ref(),
                ) {
                    return Err(AdapterError::Unauthorized);
                }
                return Err(AdapterError::AttachmentRejected(format!(
                    "the ACP agent refused the initial handshake: {}",
                    error.message
                )));
            }
            Err(failure) => {
                let mut detail = format!(
                    "the ACP agent did not finish its startup handshake: {}",
                    failure.detail()
                );
                if let Some(excerpt) = stderr.excerpt() {
                    detail.push_str(&format!(" ({excerpt})"));
                }
                return Err(AdapterError::AttachmentRejected(detail));
            }
        };
        let init: InitializeResult = acp_protocol::decode_object(value);
        match init.version() {
            Some(PROTOCOL_VERSION) => {}
            Some(other) => {
                return Err(AdapterError::AttachmentRejected(format!(
                    "this agent speaks ACP version {other}; the Hub supports version {PROTOCOL_VERSION}"
                )))
            }
            None => {
                return Err(AdapterError::AttachmentRejected(
                    "the ACP agent reported no protocol version".into(),
                ))
            }
        }
        Ok(init)
    }
}

#[async_trait]
impl AgentAdapter for AcpAdapter {
    fn product_key(&self) -> &'static str {
        PRODUCT_KEY
    }

    fn display_name(&self) -> &'static str {
        "ACP"
    }

    fn endpoint_label(&self) -> Option<&'static str> {
        Some("ACP stdio")
    }

    /// A row must stay visible only while the agent is installed. Discovery
    /// returns no candidate for a device without `agy`, and an owner-configured
    /// file that is unreadable must surface as an error rather than a phantom
    /// row.
    fn keep_unavailable_candidates(&self) -> bool {
        true
    }

    async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
        let mut candidates = Vec::new();
        for entry in self.entries()? {
            candidates.push(candidate_for(&entry));
        }
        Ok(candidates)
    }

    fn can_start(&self, candidate: &AgentCandidate) -> bool {
        candidate.product == PRODUCT_KEY
            && candidate.install == InstallState::Installed
            && candidate.store == StoreKind::Isolated
            && self
                .entries()
                .map(|entries| {
                    entries.iter().any(|entry| {
                        candidate.registration_key == entry.registration_key()
                            && candidate.agent_key == entry.agent_key()
                            && candidate.endpoint.descriptor == entry.endpoint_descriptor()
                    })
                })
                .unwrap_or(false)
    }

    async fn attach(&self, candidate: &AgentCandidate) -> Result<AttachedInstance, AdapterError> {
        if candidate.product != PRODUCT_KEY {
            return Err(AdapterError::AttachmentRejected(
                "candidate does not belong to this adapter".into(),
            ));
        }
        if candidate.store != StoreKind::Isolated {
            return Err(AdapterError::AttachmentRejected(
                "an ACP agent always uses its own connection-scoped store".into(),
            ));
        }
        let entry = self
            .entries()?
            .into_iter()
            .find(|entry| candidate.registration_key == entry.registration_key())
            .ok_or_else(|| {
                AdapterError::AttachmentRejected(
                    "candidate registration does not match a configured ACP agent".into(),
                )
            })?;
        if candidate.agent_key != entry.agent_key()
            || candidate.endpoint.descriptor != entry.endpoint_descriptor()
        {
            return Err(AdapterError::AttachmentRejected(
                "candidate identity does not match the configured ACP agent".into(),
            ));
        }
        if !entry.is_installed() {
            return Err(AdapterError::AttachmentRejected(
                "the ACP agent executable is no longer available".into(),
            ));
        }
        let attach_lock = self.attach_lock_for(&candidate.registration_key);
        let _launch = attach_lock.lock().await;
        let cwd = entry
            .cwd
            .clone()
            .or_else(|| self.config.cwd.clone())
            .filter(|cwd| cwd.is_dir());
        let transport =
            crate::transport::spawn_stdio(&entry.command, &entry.args, cwd.as_deref(), &entry.env)
                .await
                .map_err(|error| {
                    AdapterError::AttachmentRejected(format!(
                        "could not launch the ACP agent {}: {error}",
                        entry.label
                    ))
                })?;
        let stderr = transport.stderr.clone();
        let (incoming_tx, incoming_rx) = tokio::sync::mpsc::unbounded_channel::<Incoming>();
        let rpc = RpcClient::start(
            transport.parts.writer,
            transport.parts.reader,
            incoming_tx.clone(),
            self.config.request_timeout,
        );
        let init = self.startup_handshake(&rpc, &stderr).await?;
        let incarnation = new_incarnation(&entry.registration_key());
        let identity = InstanceIdentity {
            product_key: PRODUCT_KEY.into(),
            registration: entry.registration_key(),
            incarnation,
            label: entry.label.clone(),
            store: StoreKind::Isolated,
        };
        let capabilities = capabilities_for(&init);
        let connection = AcpConnection::start(
            identity.clone(),
            capabilities.clone(),
            init,
            Arc::clone(&rpc),
            incoming_tx,
            incoming_rx,
            Some(transport.child),
            stderr,
            ConnectionConfig {
                profile: entry.profile().to_string(),
                profile_label: entry.label.clone(),
                default_cwd: cwd.or_else(|| self.config.cwd.clone()),
                approval_ttl: self.config.approval_ttl,
                load_timeout: self.config.load_timeout,
                prompt_timeout: self.config.prompt_timeout,
            },
        );
        Ok(AttachedInstance {
            identity,
            capabilities,
            features: source_features(),
            connection,
        })
    }
}

/// Read-only candidate projection of one configured agent. The runtime is not
/// started, so `live` stays false until the owner enables it.
fn candidate_for(entry: &AcpAgentEntry) -> AgentCandidate {
    AgentCandidate {
        product: PRODUCT_KEY.into(),
        agent_key: entry.agent_key(),
        profile: entry.profile().to_string(),
        locator: entry.command.to_str().map(str::to_owned),
        display_hint: entry.label.clone(),
        instance_id: None,
        registration_key: entry.registration_key(),
        label: entry.label.clone(),
        endpoint: EndpointRef {
            fingerprint: entry.endpoint_fingerprint(),
            descriptor: entry.endpoint_descriptor(),
        },
        store: StoreKind::Isolated,
        install: InstallState::Installed,
        live: false,
    }
}

/// A fresh incarnation id. It is derived from the registration plus a
/// clock/counter nonce, so a restarted Hub proves a new runtime while the
/// durable registration (and therefore the Agent identity) stays put.
fn new_incarnation(registration: &str) -> String {
    let sequence = INCARNATION_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(b"whalerein/acp/incarnation/v1\0");
    hasher.update(registration.as_bytes());
    hasher.update([0u8]);
    hasher.update(nanos.to_le_bytes());
    hasher.update(sequence.to_le_bytes());
    format!("acp-incarnation:{}", hex::encode(hasher.finalize()))
}

/// Agent capabilities the adapter observed at handshake time, for diagnostics
/// and owner-facing hints.
pub fn observed_agent_capabilities(init: &InitializeResult) -> AgentCapabilities {
    init.agent_capabilities
}

/// Product key of this adapter, exported for the desktop composition point.
pub const ACP_PRODUCT: &str = PRODUCT_KEY;

/// The environment name a test or embedding build uses to pin `agy`.
pub fn binary_env_name() -> &'static str {
    registry::ANTIGRAVITY_BIN_ENV
}

/// Probe the process environment for an Antigravity binary.
pub fn probe_antigravity() -> Option<PathBuf> {
    registry::resolve_antigravity_binary(&AntigravityProbe::from_env())
}

/// Capability set an ACP connection advertises.
pub fn declared_capabilities(init: &InitializeResult) -> BTreeSet<OperationKind> {
    capabilities_for(init)
}
