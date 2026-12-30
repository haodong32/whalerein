//! Codex App Server connector.
//!
//! This crate implements the source-neutral [`whalerein_hub::AgentAdapter`]
//! contract against the user's own Codex profile. The default transport is a
//! lazily spawned `codex app-server --listen stdio://` child with
//! `CODEX_HOME` pointing at `$CODEX_HOME` (falling back to `$HOME/.codex`), so
//! the Hub never has to share a daemon or ask the user to restart Codex.
//! Explicitly configured external `unix:`/`ws://`/`stdio:` endpoints remain an
//! advanced opt-in. Shared routing, authorization and journal behavior stay in
//! `whalerein-hub`.
//!
//! Verified against `codex-cli >= 0.130.0`. See `docs/codex-app-server.md`.

pub mod approval;
pub mod connection;
pub mod discovery;
pub mod identity;
pub mod protocol;
pub mod rpc;
pub mod transport;

pub use whalerein_hub::adapter::*;
pub use whalerein_hub::types::*;
pub use whalerein_hub::{adapter, types};

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::connection::{CodexConnection, ConnectionConfig, ScopeEvidence};
use crate::discovery::{
    binary_candidates, endpoint_reachable, parse_descriptor, probe_version, resolve_codex_home,
    version_supported, EndpointKind,
};
use crate::identity::{
    agent_key, endpoint_fingerprint, external_incarnation, local_incarnation, new_nonce,
    registration_key, socket_identity,
};
use crate::protocol::{InitializeResult, JsonId, MIN_SUPPORTED_VERSION, PRODUCT_KEY};

/// How long a binary/version probe is reused. Discovery runs on the supervisor
/// tick (every couple of seconds), so spawning `codex --version` on every call
/// would be wasteful; an install or upgrade is picked up within this window.
const INSTALL_PROBE_TTL: Duration = Duration::from_secs(30);

/// An explicitly configured external App Server endpoint. The owner supplies
/// the data root so the adapter can prove which store the endpoint exposes.
#[derive(Clone, Debug)]
pub struct ExternalEndpoint {
    pub label: String,
    /// `unix:/absolute/path`, `ws://host:port` or `stdio:/absolute/binary`.
    pub descriptor: String,
    /// Codex home the endpoint is expected to serve. Required: without it the
    /// adapter cannot prove session scope.
    pub data_root: PathBuf,
    /// Explicit store identity for shared endpoints; defaults to a hash of the
    /// data root.
    pub store_id: Option<String>,
    /// Owner opt-in for a wider read scope over a shared store.
    pub opt_in: bool,
    /// Optional account pin: a ChatGPT email or an account type (`apiKey`,
    /// `chatgpt`, `amazonBedrock`).
    pub expected_account: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CodexAdapterConfig {
    /// Explicit Codex binary. When absent the adapter searches `PATH`, the
    /// `WHALEREIN_CODEX_BINARY` override and common install locations.
    pub binary: Option<PathBuf>,
    /// Explicit Codex home. Defaults to `$CODEX_HOME`, then `$HOME/.codex`.
    pub codex_home: Option<PathBuf>,
    pub label: String,
    pub externals: Vec<ExternalEndpoint>,
    /// Accept an App Server release that cannot be parsed as supported. The
    /// minimum gate is otherwise `>= 0.130.0`; capability advertisement never
    /// widens.
    pub allow_unverified_version: bool,
    pub request_timeout: Duration,
    pub approval_ttl: Duration,
    pub launch_timeout: Duration,
}

impl Default for CodexAdapterConfig {
    fn default() -> Self {
        Self {
            binary: None,
            codex_home: None,
            label: "Codex".into(),
            externals: Vec::new(),
            allow_unverified_version: false,
            request_timeout: Duration::from_secs(30),
            approval_ttl: Duration::from_secs(300),
            launch_timeout: Duration::from_secs(15),
        }
    }
}

/// Oldest App Server release the adapter accepts.
pub fn minimum_app_server_version() -> &'static str {
    MIN_SUPPORTED_VERSION
}

pub fn verified_capabilities() -> &'static [&'static str] {
    protocol::VERIFIED_CAPABILITIES
}

/// Verbs absent from the verified schema. The connector must never advertise or
/// emulate them.
pub fn absent_capabilities() -> &'static [&'static str] {
    protocol::ABSENT_CAPABILITIES
}

/// Full read-write feature advertisement shared by every Codex connection.
fn full_features() -> whalerein_hub::SourceFeatures {
    whalerein_hub::SourceFeatures {
        live_text: true,
        live_reasoning: false,
        tool_activity: true,
        conversation_notices: false,
        attachments: false,
        history_exact: false,
        questions_read: true,
        questions_answer_continued: false,
    }
}

#[derive(Clone)]
struct InstallProbe {
    at: std::time::Instant,
    binary: Option<PathBuf>,
    version: Option<String>,
    state: InstallState,
}

pub struct CodexAdapter {
    config: CodexAdapterConfig,
    codex_home: Option<PathBuf>,
    /// Serializes lazy launches so a supervisor reattach and an owner toggle
    /// cannot spawn two App Servers for the same profile at once.
    attach: tokio::sync::Mutex<()>,
    install: std::sync::Mutex<Option<InstallProbe>>,
}

impl CodexAdapter {
    pub fn new(config: CodexAdapterConfig) -> Self {
        let codex_home = resolve_codex_home(&config);
        Self {
            config,
            codex_home,
            attach: tokio::sync::Mutex::new(()),
            install: std::sync::Mutex::new(None),
        }
    }

    /// The Codex home this adapter serves, after `$CODEX_HOME`/`$HOME`
    /// resolution. `None` means the environment exposes no usable profile.
    pub fn codex_home(&self) -> Option<&Path> {
        self.codex_home.as_deref()
    }

    fn capabilities() -> BTreeSet<crate::types::OperationKind> {
        [
            crate::types::OperationKind::ListSessions,
            crate::types::OperationKind::CreateSession,
            crate::types::OperationKind::ReadHistory,
            crate::types::OperationKind::ReadState,
            crate::types::OperationKind::ReadModel,
            crate::types::OperationKind::Watch,
            crate::types::OperationKind::Send,
            crate::types::OperationKind::Interrupt,
            crate::types::OperationKind::Fork,
            crate::types::OperationKind::ListModels,
            crate::types::OperationKind::SetModel,
            crate::types::OperationKind::Approve,
            crate::types::OperationKind::AnswerQuestion,
        ]
        .into_iter()
        .collect()
    }

    fn external(&self, descriptor: &str) -> Option<&ExternalEndpoint> {
        self.config
            .externals
            .iter()
            .find(|endpoint| endpoint.descriptor == descriptor)
    }

    fn local_descriptor() -> String {
        EndpointKind::LocalStdio.descriptor()
    }

    fn local_registration(&self) -> Option<(String, String)> {
        let home = self.codex_home.as_deref()?;
        let registration = registration_key(&Self::local_descriptor(), home);
        let key = agent_key(home)?;
        Some((registration, key))
    }

    async fn resolve_binary(&self) -> Result<(PathBuf, String), (InstallState, Option<String>)> {
        let probe = self.install_probe().await;
        match probe.state {
            InstallState::Installed => match (probe.binary, probe.version) {
                (Some(binary), Some(version)) => Ok((binary, version)),
                _ => Err((InstallState::NotInstalled, None)),
            },
            state => Err((state, probe.version)),
        }
    }

    /// Probe (or reuse a recent probe of) the configured Codex binary.
    async fn install_probe(&self) -> InstallProbe {
        if let Some(probe) = self
            .install
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .filter(|probe| probe.at.elapsed() < INSTALL_PROBE_TTL)
            .cloned()
        {
            return probe;
        }
        let (state, binary, version) = self.probe_uncached().await;
        let probe = InstallProbe {
            at: std::time::Instant::now(),
            binary,
            version,
            state,
        };
        *self
            .install
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(probe.clone());
        probe
    }

    async fn probe_uncached(&self) -> (InstallState, Option<PathBuf>, Option<String>) {
        let candidates = binary_candidates(&self.config);
        if candidates.is_empty() {
            return (InstallState::NotInstalled, None, None);
        }
        let mut found = None;
        for binary in candidates {
            let Some(version) = probe_version(&binary).await else {
                continue;
            };
            if self.supports_version(&version) {
                return (InstallState::Installed, Some(binary), Some(version));
            }
            found.get_or_insert((binary, version));
        }
        match found {
            Some((binary, version)) => (InstallState::Unsupported, Some(binary), Some(version)),
            None => (InstallState::NotInstalled, None, None),
        }
    }

    async fn install_state(&self) -> (InstallState, Option<String>) {
        let probe = self.install_probe().await;
        (probe.state, probe.version)
    }

    fn supports_version(&self, version: &str) -> bool {
        self.config.allow_unverified_version || version_supported(version, MIN_SUPPORTED_VERSION)
    }

    #[cfg(test)]
    fn clear_install_cache(&self) {
        *self
            .install
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    fn verify_server_version(
        &self,
        init: &InitializeResult,
        probed: Option<&str>,
    ) -> Result<(), AdapterError> {
        let reported = user_agent_version(&init.user_agent);
        let version = reported.as_deref().or(probed);
        if self.config.allow_unverified_version {
            return Ok(());
        }
        let Some(version) = version else {
            return Err(AdapterError::AttachmentRejected(format!(
                "Codex App Server did not report a verifiable release; it is not verifiable against the minimum {MIN_SUPPORTED_VERSION}"
            )));
        };
        if !version_supported(version, MIN_SUPPORTED_VERSION) {
            return Err(AdapterError::AttachmentRejected(format!(
                "Codex App Server release {version} is older than the minimum supported {MIN_SUPPORTED_VERSION}"
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl AgentAdapter for CodexAdapter {
    fn product_key(&self) -> &'static str {
        PRODUCT_KEY
    }

    fn display_name(&self) -> &'static str {
        "Codex"
    }

    fn keep_unavailable_candidates(&self) -> bool {
        true
    }

    async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
        let mut candidates = Vec::new();
        if let (Some(home), Some((registration, key))) =
            (self.codex_home.as_deref(), self.local_registration())
        {
            let (install, _version) = self.install_state().await;
            let descriptor = Self::local_descriptor();
            candidates.push(AgentCandidate {
                product: PRODUCT_KEY.into(),
                agent_key: key,
                profile: "local".into(),
                locator: home.to_str().map(str::to_owned),
                display_hint: "Local".into(),
                instance_id: None,
                registration_key: registration,
                label: format!("{} · Local", self.config.label),
                endpoint: EndpointRef {
                    fingerprint: endpoint_fingerprint(&descriptor),
                    descriptor,
                },
                store: StoreKind::Isolated,
                install,
                // The child starts only when the owner enables the remote
                // switch, so the profile is never "live" before then.
                live: false,
            });
        }

        for endpoint in &self.config.externals {
            if candidates
                .iter()
                .any(|candidate| candidate.endpoint.descriptor == endpoint.descriptor)
            {
                continue;
            }
            let Some(kind) = parse_descriptor(&endpoint.descriptor) else {
                continue;
            };
            let store_id = endpoint
                .store_id
                .clone()
                .unwrap_or_else(|| crate::connection::store_id(&endpoint.data_root));
            candidates.push(AgentCandidate {
                product: PRODUCT_KEY.into(),
                agent_key: agent_key(&endpoint.data_root).unwrap_or_default(),
                profile: endpoint
                    .data_root
                    .file_name()
                    .and_then(std::ffi::OsStr::to_str)
                    .unwrap_or("default")
                    .into(),
                locator: endpoint.data_root.to_str().map(str::to_owned),
                display_hint: endpoint.label.clone(),
                instance_id: None,
                registration_key: registration_key(&endpoint.descriptor, &endpoint.data_root),
                label: endpoint.label.clone(),
                endpoint: EndpointRef {
                    fingerprint: endpoint_fingerprint(&endpoint.descriptor),
                    descriptor: endpoint.descriptor.clone(),
                },
                store: StoreKind::Shared {
                    store_id,
                    opt_in: endpoint.opt_in,
                },
                install: InstallState::Installed,
                live: endpoint_reachable(&kind).await,
            });
        }
        Ok(candidates)
    }

    fn can_start(&self, candidate: &AgentCandidate) -> bool {
        candidate.product == PRODUCT_KEY
            && candidate.install == InstallState::Installed
            && candidate.endpoint.descriptor == Self::local_descriptor()
            && candidate.store == StoreKind::Isolated
            && self
                .local_registration()
                .is_some_and(|(registration, key)| {
                    candidate.registration_key == registration && candidate.agent_key == key
                })
    }

    async fn attach(&self, candidate: &AgentCandidate) -> Result<AttachedInstance, AdapterError> {
        match parse_descriptor(&candidate.endpoint.descriptor) {
            Some(EndpointKind::LocalStdio) => self.attach_local(candidate).await,
            Some(kind) => self.attach_external(candidate, kind).await,
            None => Err(AdapterError::AttachmentRejected(
                "endpoint descriptor is not supported".into(),
            )),
        }
    }
}

impl CodexAdapter {
    fn login_hint() -> String {
        "Sign in to Codex before turning on remote control: run `codex login` in a terminal or sign in to Codex Desktop, then retry."
            .to_string()
    }

    /// Bound the first App Server exchange by `launch_timeout`.
    ///
    /// `request_timeout` limits every individual request; this gate also bounds
    /// how long a freshly spawned child may take before it answers the startup
    /// handshake, so a hung binary fails attachment instead of occupying the
    /// lazy-start slot until the generic request deadline.
    async fn startup_handshake(
        &self,
        rpc: &Arc<crate::rpc::RpcClient>,
    ) -> Result<InitializeResult, AdapterError> {
        match tokio::time::timeout(self.config.launch_timeout, initialize(rpc)).await {
            Ok(result) => result,
            Err(_) => Err(AdapterError::AttachmentRejected(
                "Codex App Server did not finish its startup handshake in time".to_string(),
            )),
        }
    }

    async fn attach_local(
        &self,
        candidate: &AgentCandidate,
    ) -> Result<AttachedInstance, AdapterError> {
        let home = self.codex_home.clone().ok_or_else(|| {
            AdapterError::AttachmentRejected(
                "No Codex profile is available. Set CODEX_HOME or sign in with Codex first."
                    .to_string(),
            )
        })?;
        let (registration, key) = self.local_registration().ok_or_else(|| {
            AdapterError::AttachmentRejected(
                "No stable Codex profile identity is available for this home.".to_string(),
            )
        })?;
        if candidate.registration_key != registration || candidate.agent_key != key {
            return Err(AdapterError::AttachmentRejected(
                "candidate registration does not match the local Codex profile".into(),
            ));
        }
        if candidate.store != StoreKind::Isolated {
            return Err(AdapterError::AttachmentRejected(
                "the local Codex profile must use its own connection-scoped store".into(),
            ));
        }
        let _launch = self.attach.lock().await;
        let (binary, version) = self.resolve_binary().await.map_err(|(state, found)| {
            AdapterError::AttachmentRejected(match state {
                InstallState::NotInstalled => {
                    "Codex is not installed on this device. Install the Codex CLI or Codex Desktop, then retry."
                        .to_string()
                }
                InstallState::Unsupported => match found.as_deref() {
                    Some(found) => format!(
                        "Codex {found} is older than the minimum supported {MIN_SUPPORTED_VERSION}. Update Codex, then retry."
                    ),
                    None => format!(
                        "Codex is older than the minimum supported {MIN_SUPPORTED_VERSION}. Update Codex, then retry."
                    ),
                },
                _ => match found.as_deref() {
                    Some(found) => format!(
                        "Codex App Server is unavailable (state {state:?}, version {found})"
                    ),
                    None => format!("Codex App Server is unavailable (state {state:?})"),
                },
            })
        })?;

        let transport = crate::transport::spawn_stdio(&binary, &home).map_err(|error| {
            if discovery::codex_home_ready(&home) {
                AdapterError::AttachmentRejected(format!(
                    "Could not launch Codex App Server for {}: {error}",
                    home.display()
                ))
            } else {
                AdapterError::AttachmentRejected(Self::login_hint())
            }
        })?;
        let crate::transport::StdioTransport { parts, child } = transport;
        let (rpc, requests) =
            crate::rpc::RpcClient::start(parts.writer, parts.reader, self.config.request_timeout);
        let init = self.startup_handshake(&rpc).await?;
        let expected_home = normalize_home(&home);
        let reported_home = normalize_home(Path::new(&init.codex_home));
        if reported_home != expected_home {
            return Err(AdapterError::AttachmentRejected(format!(
                "Codex reports home {} but the local profile is {}",
                init.codex_home,
                home.display()
            )));
        }
        self.verify_server_version(&init, Some(&version))?;
        let account = read_account(&rpc).await?;
        if account.requires_openai_auth && account.account.is_none() {
            return Err(AdapterError::AttachmentRejected(Self::login_hint()));
        }

        let incarnation = local_incarnation(&registration, &new_nonce());
        let identity = InstanceIdentity {
            product_key: PRODUCT_KEY.into(),
            registration,
            incarnation,
            label: self.config.label.clone(),
            store: StoreKind::Isolated,
        };
        let connection = CodexConnection::start(
            identity.clone(),
            Self::capabilities(),
            rpc,
            requests,
            ScopeEvidence {
                store: StoreKind::Isolated,
                store_id: crate::connection::store_id(&expected_home),
                codex_home: expected_home,
            },
            ConnectionConfig {
                approval_ttl: self.config.approval_ttl,
            },
            init,
            Some(child),
        );
        Ok(AttachedInstance {
            identity,
            capabilities: connection.capabilities().clone(),
            features: full_features(),
            connection,
        })
    }

    async fn attach_external(
        &self,
        candidate: &AgentCandidate,
        kind: EndpointKind,
    ) -> Result<AttachedInstance, AdapterError> {
        let endpoint = self
            .external(&candidate.endpoint.descriptor)
            .ok_or_else(|| {
                AdapterError::AttachmentRejected(
                    "external endpoint is not explicitly configured".into(),
                )
            })?
            .clone();
        let descriptor = kind.descriptor();
        let registration = registration_key(&descriptor, &endpoint.data_root);
        if candidate.registration_key != registration
            || agent_key(&endpoint.data_root).as_deref() != Some(candidate.agent_key.as_str())
        {
            return Err(AdapterError::AttachmentRejected(
                "candidate registration does not match the configured endpoint".into(),
            ));
        }
        let expected_store = StoreKind::Shared {
            store_id: endpoint
                .store_id
                .clone()
                .unwrap_or_else(|| crate::connection::store_id(&endpoint.data_root)),
            opt_in: endpoint.opt_in,
        };
        if candidate.store != expected_store {
            return Err(AdapterError::AttachmentRejected(
                "candidate store does not match the configured endpoint".into(),
            ));
        }

        let _launch = self.attach.lock().await;
        let (parts, child) = match &kind {
            #[cfg(unix)]
            EndpointKind::ExternalUnix(path) => {
                if !crate::identity::is_user_private(path) {
                    return Err(AdapterError::AttachmentRejected(
                        "external socket is not user-private".into(),
                    ));
                }
                (
                    crate::transport::connect_unix_socket(path)
                        .await
                        .map_err(|error| AdapterError::Transport(error.to_string()))?,
                    None,
                )
            }
            #[cfg(not(unix))]
            EndpointKind::ExternalUnix(_) => return Err(AdapterError::Unsupported),
            EndpointKind::ExternalWs(url) => (
                crate::transport::connect_tcp(url)
                    .await
                    .map_err(|error| AdapterError::Transport(error.to_string()))?,
                None,
            ),
            EndpointKind::Stdio(binary) => {
                if !binary.is_file() {
                    return Err(AdapterError::AttachmentRejected(
                        "external stdio binary does not exist".into(),
                    ));
                }
                let transport = crate::transport::spawn_stdio(binary, &endpoint.data_root)
                    .map_err(|error| AdapterError::Transport(error.to_string()))?;
                (transport.parts, Some(transport.child))
            }
            EndpointKind::LocalStdio => {
                return Err(AdapterError::AttachmentRejected(
                    "local endpoint misrouted".into(),
                ))
            }
        };
        let (rpc, requests) =
            crate::rpc::RpcClient::start(parts.writer, parts.reader, self.config.request_timeout);
        let init = self.startup_handshake(&rpc).await?;
        let reported_home = normalize_home(Path::new(&init.codex_home));
        let expected_home = normalize_home(&endpoint.data_root);
        if reported_home != expected_home {
            return Err(AdapterError::AttachmentRejected(format!(
                "server reports Codex home {} but the endpoint is configured for {}",
                init.codex_home,
                endpoint.data_root.display()
            )));
        }
        self.verify_server_version(&init, None)?;
        let account = read_account(&rpc).await?;
        if let Some(expected) = &endpoint.expected_account {
            let matched = account
                .account
                .as_ref()
                .map(|account| {
                    account.email.as_deref() == Some(expected.as_str()) || account.kind == *expected
                })
                .unwrap_or(false);
            if !matched {
                return Err(AdapterError::AttachmentRejected(
                    "external endpoint account does not match the owner's pin".into(),
                ));
            }
        }
        let store_id = endpoint
            .store_id
            .clone()
            .unwrap_or_else(|| crate::connection::store_id(&endpoint.data_root));
        let incarnation = match &kind {
            EndpointKind::Stdio(_) => local_incarnation(&registration, &new_nonce()),
            _ => {
                let endpoint_instance = kind.path().and_then(socket_identity);
                external_incarnation(
                    &registration,
                    &descriptor,
                    endpoint_instance.as_deref(),
                    &init.user_agent,
                    &init.codex_home,
                )
            }
        };
        let identity = InstanceIdentity {
            product_key: PRODUCT_KEY.into(),
            registration,
            incarnation,
            label: endpoint.label.clone(),
            store: expected_store.clone(),
        };
        let connection = CodexConnection::start(
            identity.clone(),
            Self::capabilities(),
            rpc,
            requests,
            ScopeEvidence {
                store: expected_store,
                store_id,
                codex_home: expected_home,
            },
            ConnectionConfig {
                approval_ttl: self.config.approval_ttl,
            },
            init,
            child,
        );
        Ok(AttachedInstance {
            identity,
            capabilities: connection.capabilities().clone(),
            features: full_features(),
            connection,
        })
    }
}

/// Canonical form of a Codex home for proving the launched server serves it.
/// A home that does not exist yet (first login pending) is compared by its
/// absolute lexical path.
fn normalize_home(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

async fn initialize(rpc: &Arc<crate::rpc::RpcClient>) -> Result<InitializeResult, AdapterError> {
    let params = serde_json::json!({
        "clientInfo": {
            "name": "whalerein-hub",
            "title": "WhaleRein Hub",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "capabilities": { "experimentalApi": true },
    });
    let result = rpc
        .request(protocol::method::INITIALIZE, params)
        .await
        .map_err(|failure| AdapterError::Transport(failure.detail))?;
    let value = result.map_err(|error| AdapterError::Protocol(error.message))?;
    let init: InitializeResult =
        serde_json::from_value(value).map_err(|error| AdapterError::Protocol(error.to_string()))?;
    rpc.notify(protocol::method::INITIALIZED, serde_json::json!({}))
        .await
        .map_err(|failure| AdapterError::Transport(failure.detail))?;
    Ok(init)
}

async fn read_account(
    rpc: &Arc<crate::rpc::RpcClient>,
) -> Result<protocol::AccountResult, AdapterError> {
    let result = rpc
        .request(protocol::method::ACCOUNT_READ, serde_json::json!({}))
        .await
        .map_err(|failure| AdapterError::Transport(failure.detail))?;
    let value = result.map_err(|error| AdapterError::Protocol(error.message))?;
    serde_json::from_value(value).map_err(|error| AdapterError::Protocol(error.to_string()))
}

fn user_agent_version(user_agent: &str) -> Option<String> {
    let first = user_agent.split_whitespace().next()?;
    let (_, version) = first.split_once('/')?;
    // Keep the whole release token. Truncating at the first non-digit would
    // turn a prerelease or build suffix (0.130.0-alpha, 0.130.0+local) into the
    // minimum release and let an unverified build pass the gate unexamined.
    let version = version.trim_end_matches([')', ',', ';']);
    (!version.is_empty() && version.chars().any(|character| character.is_ascii_digit()))
        .then(|| version.to_string())
}

/// Exposed for tests that need to synthesize a native request id shape.
pub fn json_request_id(value: i64) -> JsonId {
    JsonId::Number(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::OperationKind::{
        AnswerQuestion, Approve, Fork, Interrupt, ListComposerCommands, QueueEdit, QueueList,
        QueuePromote, QueueRemove, Send, SetModel,
    };

    fn local_config(home: &Path, binary: &Path) -> CodexAdapterConfig {
        CodexAdapterConfig {
            binary: Some(binary.to_path_buf()),
            codex_home: Some(home.to_path_buf()),
            ..CodexAdapterConfig::default()
        }
    }

    fn version_script(directory: &Path, output: &str) -> PathBuf {
        let path = directory.join("codex-version");
        std::fs::write(&path, format!("#!/bin/sh\nprintf '%s\\n' '{output}'\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        path
    }

    #[test]
    fn user_agent_version_is_parsed() {
        let agent = "whalerein-hub/0.130.0 (Mac OS 27.0.1; arm64) unknown (whalerein-hub; 0.1.0)";
        assert_eq!(user_agent_version(agent), Some("0.130.0".into()));
        assert_eq!(user_agent_version("no-version-here"), None);
    }

    #[test]
    fn absent_queue_verbs_are_not_capabilities() {
        let capabilities = CodexAdapter::capabilities();
        for absent in [QueueList, QueueEdit, QueueRemove, QueuePromote] {
            assert!(!capabilities.contains(&absent));
        }
        // The pinned App Server protocol exposes no slash-command or skill
        // catalog, so no composer catalog is advertised or emulated.
        assert!(!capabilities.contains(&ListComposerCommands));
        for present in [Send, Interrupt, Fork, SetModel, Approve, AnswerQuestion] {
            assert!(capabilities.contains(&present));
        }
    }

    #[test]
    fn version_gate_accepts_the_minimum_and_newer_releases() {
        let adapter = CodexAdapter::new(CodexAdapterConfig::default());
        assert!(adapter.supports_version(MIN_SUPPORTED_VERSION));
        assert!(adapter.supports_version("0.171.0-alpha.13.2"));
        assert!(adapter.supports_version("1.0.0"));
        assert!(!adapter.supports_version("0.129.0"));
        assert!(!adapter.supports_version("garbage"));
        let relaxed = CodexAdapter::new(CodexAdapterConfig {
            allow_unverified_version: true,
            ..CodexAdapterConfig::default()
        });
        assert!(relaxed.supports_version("garbage"));
    }

    #[test]
    fn public_accessors_pin_the_protocol_surface() {
        assert_eq!(minimum_app_server_version(), MIN_SUPPORTED_VERSION);
        assert!(verified_capabilities().contains(&"send"));
        assert!(absent_capabilities().contains(&"queue_list"));
        assert!(!verified_capabilities().contains(&"queue_list"));
        assert_eq!(json_request_id(9), JsonId::Number(9));
        assert_eq!(PRODUCT_KEY, "codex");
        assert!(full_features().live_text);
        assert!(full_features().tool_activity);
    }

    #[test]
    fn user_agent_versions_are_extracted_defensively() {
        assert_eq!(user_agent_version(""), None);
        assert_eq!(user_agent_version("no-slash"), None);
        assert_eq!(user_agent_version("name/"), None);
        assert_eq!(user_agent_version("name/abc"), None);
        assert_eq!(user_agent_version("name/1.2.3 rest"), Some("1.2.3".into()));
        assert_eq!(
            user_agent_version("whalerein-hub/0.130.0 (Mac; arm64)"),
            Some("0.130.0".into())
        );
    }

    #[test]
    fn version_gate_rejects_older_releases_in_every_user_agent_shape() {
        let adapter = CodexAdapter::new(CodexAdapterConfig::default());
        assert!(adapter
            .verify_server_version(&init("codex-app-server/0.130.0 (Mac OS; arm64)"), None)
            .is_ok());
        assert!(adapter
            .verify_server_version(
                &init("codex-app-server/0.171.0-alpha.13.2 (Mac OS; arm64)"),
                None
            )
            .is_ok());
        // Extra trailing numeric components are tolerated: the release is still
        // newer than the minimum gate, and the adapter never truncates it.
        assert!(adapter
            .verify_server_version(&init("codex-app-server/0.171.0.1 (Mac OS; arm64)"), None)
            .is_ok());
        for agent in ["codex-app-server/0.129.9", "codex-app-server/0.100.0"] {
            assert!(
                adapter.verify_server_version(&init(agent), None).is_err(),
                "an older release must be rejected: {agent:?}"
            );
        }
    }

    fn init(user_agent: &str) -> InitializeResult {
        InitializeResult {
            codex_home: "/tmp".into(),
            user_agent: user_agent.into(),
            platform_family: "unix".into(),
            platform_os: "macos".into(),
        }
    }

    #[test]
    fn server_version_gate_uses_the_reported_or_probed_release() {
        let adapter = CodexAdapter::new(CodexAdapterConfig::default());
        assert!(adapter
            .verify_server_version(&init("codex/0.130.0 (test)"), None)
            .is_ok());
        let error = adapter
            .verify_server_version(&init("codex/0.129.0 (test)"), None)
            .unwrap_err();
        assert!(format!("{error}").contains("0.129.0"));
        assert!(adapter
            .verify_server_version(&init("garbage"), Some(MIN_SUPPORTED_VERSION))
            .is_ok());
        let error = adapter
            .verify_server_version(&init("garbage"), Some("0.129.0"))
            .unwrap_err();
        assert!(format!("{error}").contains("0.129.0"));
        let error = adapter
            .verify_server_version(&init("garbage"), None)
            .expect_err("an unverifiable release must be rejected without an explicit opt-in");
        assert!(format!("{error}").contains("minimum"), "{error}");

        let relaxed = CodexAdapter::new(CodexAdapterConfig {
            allow_unverified_version: true,
            ..CodexAdapterConfig::default()
        });
        assert!(relaxed
            .verify_server_version(&init("codex/0.129.0 (test)"), None)
            .is_ok());
        assert!(relaxed
            .verify_server_version(&init("garbage"), None)
            .is_ok());
    }

    #[test]
    fn home_normalization_tolerates_missing_paths() {
        let missing = Path::new("/nonexistent/whalerein/codex");
        assert_eq!(normalize_home(missing), missing.to_path_buf());
        let directory = tempfile::tempdir().unwrap();
        let actual = directory.path().join("home");
        std::fs::create_dir(&actual).unwrap();
        let indirect = directory.path().join("home").join(".");
        assert_eq!(normalize_home(&indirect), normalize_home(&actual));
    }

    #[test]
    fn external_lookup_requires_an_exact_descriptor() {
        let adapter = CodexAdapter::new(CodexAdapterConfig {
            externals: vec![ExternalEndpoint {
                label: "external".into(),
                descriptor: "unix:/tmp/a.sock".into(),
                data_root: PathBuf::from("/tmp"),
                store_id: None,
                opt_in: false,
                expected_account: None,
            }],
            ..CodexAdapterConfig::default()
        });
        assert!(adapter.external("unix:/tmp/a.sock").is_some());
        assert!(adapter.external("unix:/tmp/b.sock").is_none());
    }

    #[tokio::test]
    async fn install_state_distinguishes_missing_unsupported_and_installed() {
        let directory = tempfile::tempdir().unwrap();

        let installed = CodexAdapter::new(CodexAdapterConfig {
            binary: Some(version_script(directory.path(), "codex-cli 0.130.0")),
            codex_home: Some(directory.path().join("home")),
            ..CodexAdapterConfig::default()
        });
        let (state, version) = installed.install_state().await;
        assert_eq!(state, InstallState::Installed);
        assert_eq!(version.as_deref(), Some("0.130.0"));

        let newer = CodexAdapter::new(CodexAdapterConfig {
            binary: Some(version_script(
                directory.path(),
                "codex-cli 0.171.0-alpha.13.2",
            )),
            codex_home: Some(directory.path().join("home")),
            ..CodexAdapterConfig::default()
        });
        let (state, version) = newer.install_state().await;
        assert_eq!(state, InstallState::Installed);
        assert_eq!(version.as_deref(), Some("0.171.0-alpha.13.2"));

        let unsupported = CodexAdapter::new(CodexAdapterConfig {
            binary: Some(version_script(directory.path(), "codex-cli 0.129.0")),
            codex_home: Some(directory.path().join("home")),
            ..CodexAdapterConfig::default()
        });
        let (state, version) = unsupported.install_state().await;
        assert_eq!(state, InstallState::Unsupported);
        assert_eq!(version.as_deref(), Some("0.129.0"));

        let not_installed = CodexAdapter::new(CodexAdapterConfig {
            binary: Some(directory.path().join("missing-codex")),
            codex_home: Some(directory.path().join("home")),
            ..CodexAdapterConfig::default()
        });
        assert_eq!(
            not_installed.install_state().await,
            (InstallState::NotInstalled, None)
        );
    }

    #[tokio::test]
    async fn binary_selection_skips_a_broken_or_incompatible_launcher() {
        let directory = tempfile::tempdir().unwrap();
        let wrong_dir = directory.path().join("wrong");
        let supported_dir = directory.path().join("supported");
        std::fs::create_dir(&wrong_dir).unwrap();
        std::fs::create_dir(&supported_dir).unwrap();
        let wrong = version_script(&wrong_dir, "codex-cli 0.120.0");
        let supported = version_script(
            &supported_dir,
            &format!("codex-cli {MIN_SUPPORTED_VERSION}"),
        );
        let adapter = CodexAdapter::new(CodexAdapterConfig {
            codex_home: Some(directory.path().join("home")),
            ..CodexAdapterConfig::default()
        });

        assert_eq!(
            select_binary_for_test(
                &adapter,
                vec![directory.path().join("broken"), wrong, supported.clone()]
            )
            .await,
            Ok((supported, MIN_SUPPORTED_VERSION.into()))
        );
    }

    /// Select the first candidate that reports a supported release, exactly as
    /// discovery does when several installs are present.
    async fn select_binary_for_test(
        adapter: &CodexAdapter,
        candidates: Vec<PathBuf>,
    ) -> Result<(PathBuf, String), (InstallState, Option<String>)> {
        let mut found = None;
        for binary in candidates {
            let Some(version) = probe_version(&binary).await else {
                continue;
            };
            if adapter.supports_version(&version) {
                return Ok((binary, version));
            }
            found.get_or_insert((binary, version));
        }
        match found {
            Some((_binary, version)) => Err((InstallState::Unsupported, Some(version))),
            None => Err((InstallState::NotInstalled, None)),
        }
    }

    #[tokio::test]
    async fn discovery_keeps_the_local_candidate_when_codex_is_absent() {
        let directory = tempfile::tempdir().unwrap();
        let adapter = CodexAdapter::new(CodexAdapterConfig {
            binary: Some(directory.path().join("missing-codex")),
            codex_home: Some(directory.path().join("codex-home")),
            ..CodexAdapterConfig::default()
        });
        let candidates = adapter.discover().await.unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].label, "Codex · Local");
        assert_eq!(candidates[0].profile, "local");
        assert_eq!(candidates[0].install, InstallState::NotInstalled);
        assert!(!candidates[0].live);
        assert!(!candidates[0].agent_key.is_empty());
        assert!(!adapter.can_start(&candidates[0]));
    }

    #[tokio::test]
    async fn discovery_reports_a_ready_local_profile_before_login() {
        let directory = tempfile::tempdir().unwrap();
        let binary = version_script(directory.path(), "codex-cli 0.130.0");
        let home = directory.path().join("not-created-yet");
        let adapter = CodexAdapter::new(local_config(&home, &binary));
        let candidates = adapter.discover().await.unwrap();
        assert_eq!(candidates.len(), 1);
        let candidate = &candidates[0];
        assert_eq!(candidate.install, InstallState::Installed);
        assert!(adapter.can_start(candidate));
        assert!(
            !candidate.agent_key.is_empty(),
            "an uninitialized ~/.codex must keep a stable profile identity"
        );
        // The same profile identity survives the directory appearing.
        std::fs::create_dir(&home).unwrap();
        adapter.clear_install_cache();
        let after = adapter.discover().await.unwrap().remove(0);
        assert_eq!(after.agent_key, candidate.agent_key);
    }

    #[tokio::test]
    async fn external_candidates_are_discovered_but_cannot_be_lazily_started() {
        let directory = tempfile::tempdir().unwrap();
        let binary = version_script(directory.path(), "codex-cli 0.130.0");
        let adapter = CodexAdapter::new(CodexAdapterConfig {
            binary: Some(binary.clone()),
            codex_home: Some(directory.path().join("home")),
            externals: vec![ExternalEndpoint {
                label: "Advanced".into(),
                descriptor: EndpointKind::Stdio(binary.clone()).descriptor(),
                data_root: directory.path().to_path_buf(),
                store_id: None,
                opt_in: true,
                expected_account: None,
            }],
            ..CodexAdapterConfig::default()
        });
        let candidates = adapter.discover().await.unwrap();
        let external = candidates
            .iter()
            .find(|candidate| candidate.label == "Advanced")
            .expect("external candidate");
        assert!(!adapter.can_start(external));
        assert!(matches!(
            external.store,
            StoreKind::Shared { opt_in: true, .. }
        ));
    }

    async fn attach_error(adapter: &CodexAdapter, candidate: &AgentCandidate) -> AdapterError {
        match adapter.attach(candidate).await {
            Ok(_) => panic!("attachment must be rejected"),
            Err(error) => error,
        }
    }

    #[tokio::test]
    async fn local_attach_rejects_a_foreign_registration_before_launching() {
        let directory = tempfile::tempdir().unwrap();
        let binary = version_script(directory.path(), "codex-cli 0.130.0");
        let adapter = CodexAdapter::new(local_config(&directory.path().join("home"), &binary));
        let mut candidate = adapter.discover().await.unwrap().remove(0);
        candidate.registration_key = "foreign".into();
        let error = attach_error(&adapter, &candidate).await;
        assert!(format!("{error}").contains("does not match"));
        let mut candidate = adapter.discover().await.unwrap().remove(0);
        candidate.store = StoreKind::Shared {
            store_id: "store".into(),
            opt_in: true,
        };
        let error = attach_error(&adapter, &candidate).await;
        assert!(format!("{error}").contains("own connection-scoped store"));
        let mut candidate = adapter.discover().await.unwrap().remove(0);
        candidate.endpoint.descriptor = "tcp://x".into();
        let error = attach_error(&adapter, &candidate).await;
        assert!(
            format!("{error}").contains("endpoint descriptor is not supported"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn external_attach_requires_an_exactly_configured_candidate() {
        let directory = tempfile::tempdir().unwrap();
        let adapter = CodexAdapter::new(CodexAdapterConfig {
            binary: Some(directory.path().join("missing")),
            codex_home: Some(directory.path().join("home")),
            externals: vec![ExternalEndpoint {
                label: "Advanced".into(),
                descriptor: "unix:/tmp/whalerein-nonexistent.sock".into(),
                data_root: directory.path().to_path_buf(),
                store_id: None,
                opt_in: false,
                expected_account: None,
            }],
            ..CodexAdapterConfig::default()
        });
        let candidate = adapter
            .discover()
            .await
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.label == "Advanced")
            .expect("external candidate");
        let error = attach_error(&adapter, &candidate).await;
        assert!(
            format!("{error}").contains("does not match")
                || format!("{error}").contains("not user-private")
        );
    }

    struct SilentReader;

    #[async_trait]
    impl crate::transport::JsonReader for SilentReader {
        async fn read(
            &mut self,
        ) -> Result<Option<serde_json::Value>, crate::transport::TransportError> {
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    struct NullWriter;

    #[async_trait]
    impl crate::transport::JsonWriter for NullWriter {
        async fn write(
            &mut self,
            _value: serde_json::Value,
        ) -> Result<(), crate::transport::TransportError> {
            Ok(())
        }

        async fn close(&mut self) {}
    }

    #[tokio::test]
    async fn a_silent_child_fails_the_bounded_startup_handshake() {
        let (rpc, _requests) = crate::rpc::RpcClient::start(
            Box::new(NullWriter),
            Box::new(SilentReader),
            Duration::from_secs(5),
        );
        let adapter = CodexAdapter::new(CodexAdapterConfig {
            launch_timeout: Duration::from_millis(10),
            ..CodexAdapterConfig::default()
        });
        let error = adapter
            .startup_handshake(&rpc)
            .await
            .expect_err("a silent server must not attach");
        assert!(format!("{error}").contains("handshake"), "{error}");
    }
}
