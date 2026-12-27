//! Codex App Server connector.
//!
//! This crate implements the source-neutral [`whalerein_hub::AgentAdapter`]
//! contract against a managed or explicitly attached Codex App Server. Shared
//! routing, authorization and journal behavior stay in `whalerein-hub`.
//!
//! Verified against `codex-cli 0.130.0`. See `docs/codex-app-server.md`.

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
    binary_candidates, default_data_root, endpoint_reachable, parse_descriptor, probe_version,
    EndpointKind,
};
use crate::identity::{
    agent_key, endpoint_fingerprint, ensure_private_dir, external_incarnation, is_user_private,
    managed_incarnation, managed_log_path, managed_provenance_path, managed_run_dir,
    managed_socket_path, new_nonce, process_alive, read_provenance, registration_key,
    socket_identity, write_provenance, ManagedProvenance,
};
use crate::protocol::{InitializeResult, JsonId, PINNED_VERSION, PRODUCT_KEY};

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
    /// Optional account pin: a Chatgpt email or an account type (`apiKey`,
    /// `chatgpt`, `amazonBedrock`).
    pub expected_account: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CodexAdapterConfig {
    /// Explicit Codex binary. When absent the adapter searches `PATH`, the
    /// `WHALEREIN_CODEX_BINARY` override and common install locations.
    pub binary: Option<PathBuf>,
    /// Persistent managed Codex home. Defaults to a per-user application data
    /// directory.
    pub data_root: Option<PathBuf>,
    pub label: String,
    pub externals: Vec<ExternalEndpoint>,
    /// Accept an App Server release other than the pinned one. Capability
    /// advertisement never widens; this only relaxes the attach gate.
    pub allow_unverified_version: bool,
    pub request_timeout: Duration,
    pub approval_ttl: Duration,
    pub launch_timeout: Duration,
}

impl Default for CodexAdapterConfig {
    fn default() -> Self {
        Self {
            binary: None,
            data_root: None,
            label: "Codex".into(),
            externals: Vec::new(),
            allow_unverified_version: false,
            request_timeout: Duration::from_secs(30),
            approval_ttl: Duration::from_secs(300),
            launch_timeout: Duration::from_secs(15),
        }
    }
}

pub fn pinned_app_server_version() -> &'static str {
    PINNED_VERSION
}

pub fn verified_capabilities() -> &'static [&'static str] {
    protocol::VERIFIED_CAPABILITIES
}

/// Verbs absent from the pinned schema. The connector must never advertise or
/// emulate them.
pub fn absent_capabilities() -> &'static [&'static str] {
    protocol::ABSENT_CAPABILITIES
}

pub struct CodexAdapter {
    config: CodexAdapterConfig,
    data_root: PathBuf,
    managed_attach: tokio::sync::Mutex<()>,
    local: Option<ExternalEndpoint>,
    existing_only: bool,
}

impl CodexAdapter {
    pub fn new(config: CodexAdapterConfig) -> Self {
        let data_root = config.data_root.clone().unwrap_or_else(default_data_root);
        // Managed descriptors are derived from this path; keep them identical
        // to the canonical path recorded in the provenance file so a later
        // process can re-attach to the same managed App Server.
        let data_root = data_root.canonicalize().unwrap_or(data_root);
        Self {
            local: None,
            existing_only: false,
            config,
            data_root,
            managed_attach: tokio::sync::Mutex::new(()),
        }
    }

    /// Offer only already-running external App Servers. The local source
    /// uses a private socket and grants observation without control.
    pub fn with_local_profile(mut self) -> Self {
        self.existing_only = true;
        self.local = discovery::local_endpoint()
            .filter(|endpoint| canonical_path(&endpoint.data_root) != self.data_root);
        self
    }

    pub fn data_root(&self) -> &Path {
        &self.data_root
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
        self.local
            .iter()
            .chain(self.config.externals.iter())
            .find(|endpoint| endpoint.descriptor == descriptor)
    }

    fn is_local(&self, descriptor: &str) -> bool {
        self.local
            .as_ref()
            .is_some_and(|endpoint| endpoint.descriptor == descriptor)
    }

    async fn resolve_binary(&self) -> Result<(PathBuf, String), (InstallState, Option<String>)> {
        self.select_binary(binary_candidates(&self.config)).await
    }

    async fn select_binary(
        &self,
        candidates: Vec<PathBuf>,
    ) -> Result<(PathBuf, String), (InstallState, Option<String>)> {
        if candidates.is_empty() {
            return Err((InstallState::NotInstalled, None));
        }
        let mut found_version = None;
        for binary in candidates {
            if let Some(version) = probe_version(&binary).await {
                if self.supports_version(&version) {
                    return Ok((binary, version));
                }
                if found_version.is_none() {
                    found_version = Some(version);
                }
            }
        }
        Err((InstallState::Unsupported, found_version))
    }

    async fn install_state(&self) -> (InstallState, Option<String>) {
        match self.resolve_binary().await {
            Ok((_, version)) => (InstallState::Installed, Some(version)),
            Err(state) => state,
        }
    }

    fn supports_version(&self, version: &str) -> bool {
        version == PINNED_VERSION || self.config.allow_unverified_version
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
        if !self.existing_only {
            let (install, _version) = self.install_state().await;
            let managed = EndpointKind::ManagedUnix(managed_socket_path(&self.data_root));
            let descriptor = managed.descriptor();
            candidates.push(AgentCandidate {
                product: PRODUCT_KEY.into(),
                agent_key: agent_key(&self.data_root).unwrap_or_default(),
                profile: "default".into(),
                locator: self.data_root.to_str().map(str::to_owned),
                display_hint: self.config.label.clone(),
                instance_id: None,
                registration_key: registration_key(&descriptor, &self.data_root),
                label: self.config.label.clone(),
                endpoint: EndpointRef {
                    fingerprint: endpoint_fingerprint(&descriptor),
                    descriptor: descriptor.clone(),
                },
                store: StoreKind::Isolated,
                install,
                live: endpoint_reachable(&managed).await,
            });
        }

        for endpoint in self.local.iter().chain(self.config.externals.iter()) {
            if candidates
                .iter()
                .any(|candidate| candidate.endpoint.descriptor == endpoint.descriptor)
            {
                continue;
            }
            let Some(kind) = parse_descriptor(&endpoint.descriptor) else {
                continue;
            };
            let local = self.is_local(&endpoint.descriptor);
            if self.existing_only && matches!(kind, EndpointKind::Stdio(_)) {
                continue;
            }
            let eligible_endpoint = !local
                || matches!(&kind, EndpointKind::ExternalUnix(path)
                if discovery::private_unix_socket(path));
            let store_id = endpoint
                .store_id
                .clone()
                .unwrap_or_else(|| crate::connection::store_id(&endpoint.data_root));
            candidates.push(AgentCandidate {
                product: PRODUCT_KEY.into(),
                agent_key: agent_key(&endpoint.data_root).unwrap_or_default(),
                profile: if self.is_local(&endpoint.descriptor) {
                    "local"
                } else {
                    endpoint
                        .data_root
                        .file_name()
                        .and_then(std::ffi::OsStr::to_str)
                        .unwrap_or("default")
                }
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
                live: eligible_endpoint && endpoint_reachable(&kind).await,
            });
        }
        Ok(candidates)
    }

    fn can_start(&self, candidate: &AgentCandidate) -> bool {
        !self.existing_only
            && candidate.install == InstallState::Installed
            && candidate.store == StoreKind::Isolated
            && candidate.endpoint.descriptor
                == EndpointKind::ManagedUnix(managed_socket_path(&self.data_root)).descriptor()
    }

    async fn attach(&self, candidate: &AgentCandidate) -> Result<AttachedInstance, AdapterError> {
        let (attached, guard) = self.attach_inner(candidate).await?;
        guard.disarm();
        Ok(attached)
    }
}

/// Kills a process this attach launched when the attach fails. A successful
/// attach disarms it; dropping a `std::process::Child` never kills.
enum Launched {
    Standard(std::process::Child),
    Tokio(Box<tokio::process::Child>),
}

struct LaunchGuard {
    child: Option<Launched>,
}

impl LaunchGuard {
    fn new() -> Self {
        Self { child: None }
    }

    fn disarm(mut self) {
        if let Some(Launched::Standard(mut child)) = self.child.take() {
            // Reap an exited App Server while Hub is still alive so a stale
            // zombie PID cannot keep its replacement from starting.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

impl Drop for LaunchGuard {
    fn drop(&mut self) {
        match self.child.take() {
            Some(Launched::Standard(mut child)) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            Some(Launched::Tokio(mut child)) => {
                let _ = child.start_kill();
            }
            None => {}
        }
    }
}

impl CodexAdapter {
    async fn attach_inner(
        &self,
        candidate: &AgentCandidate,
    ) -> Result<(AttachedInstance, LaunchGuard), AdapterError> {
        if let Some(kind) = parse_descriptor(&candidate.endpoint.descriptor) {
            // `unix:` descriptors are shared by managed and external endpoints,
            // so routing must use the descriptor the adapter itself generated
            // for its managed socket. Registration and store checks still run
            // inside both attach paths.
            let managed = EndpointKind::ManagedUnix(managed_socket_path(&self.data_root));
            let managed_registration = registration_key(&managed.descriptor(), &self.data_root);
            if !self.existing_only
                && candidate.endpoint.descriptor == managed.descriptor()
                && (candidate.store == StoreKind::Isolated
                    || candidate.registration_key == managed_registration)
            {
                return self.attach_managed(candidate).await;
            }
            return self.attach_external(candidate, kind).await;
        }
        Err(AdapterError::AttachmentRejected(
            "endpoint descriptor is not supported".into(),
        ))
    }

    async fn attach_managed(
        &self,
        candidate: &AgentCandidate,
    ) -> Result<(AttachedInstance, LaunchGuard), AdapterError> {
        let socket = managed_socket_path(&self.data_root);
        let descriptor = EndpointKind::ManagedUnix(socket.clone()).descriptor();
        let registration = registration_key(&descriptor, &self.data_root);
        let profile_key = agent_key(&self.data_root).ok_or_else(|| {
            AdapterError::AttachmentRejected(
                "managed data root is not usable for Agent identity".into(),
            )
        })?;
        if candidate.registration_key != registration || candidate.agent_key != profile_key {
            return Err(AdapterError::AttachmentRejected(
                "candidate registration does not match the managed data root".into(),
            ));
        }
        if candidate.store != StoreKind::Isolated {
            return Err(AdapterError::AttachmentRejected(
                "managed endpoint must use an isolated store".into(),
            ));
        }
        let _launch = self.managed_attach.lock().await;
        let (binary, version) = self.resolve_binary().await.map_err(|(state, found)| {
            AdapterError::AttachmentRejected(format!(
                "Codex App Server {PINNED_VERSION} is required (state {state:?}, version {found:?})"
            ))
        })?;

        ensure_private_dir(&self.data_root).map_err(|error| {
            AdapterError::AttachmentRejected(format!("managed data root is not usable: {error}"))
        })?;
        ensure_private_dir(&managed_run_dir(&self.data_root)).map_err(|error| {
            AdapterError::AttachmentRejected(format!(
                "managed run directory is not usable: {error}"
            ))
        })?;

        let provenance_path = managed_provenance_path(&self.data_root);
        let mut guard = LaunchGuard::new();
        let provenance = if socket.exists() {
            if !is_user_private(&socket) {
                return Err(AdapterError::AttachmentRejected(
                    "managed endpoint is not user-private; refusing ambiguous ownership".into(),
                ));
            }
            let Some(provenance) = read_provenance(&provenance_path) else {
                return Err(AdapterError::AttachmentRejected(
                    "managed endpoint exists without ownership provenance".into(),
                ));
            };
            if provenance.registration != registration
                || provenance.socket != socket.to_string_lossy()
            {
                return Err(AdapterError::AttachmentRejected(
                    "managed endpoint belongs to a different registration".into(),
                ));
            }
            if !process_alive(provenance.pid) {
                // The owner died without cleaning up: a replacement may start
                // from the same persistent store.
                let _ = std::fs::remove_file(&socket);
                self.launch_managed(&binary, &socket, &registration, &mut guard)
                    .await?
            } else {
                provenance
            }
        } else if let Some(provenance) = read_provenance(&provenance_path) {
            if process_alive(provenance.pid) {
                return Err(AdapterError::AttachmentRejected(
                    "provenance names a live App Server whose endpoint is missing".into(),
                ));
            }
            self.launch_managed(&binary, &socket, &registration, &mut guard)
                .await?
        } else {
            self.launch_managed(&binary, &socket, &registration, &mut guard)
                .await?
        };

        let parts = wait_for_unix(&socket, self.config.launch_timeout).await?;
        let (rpc, requests) =
            crate::rpc::RpcClient::start(parts.writer, parts.reader, self.config.request_timeout);
        let init = initialize(&rpc).await?;
        let reported_home = canonical_path(Path::new(&init.codex_home));
        let expected_home = canonical_path(&self.data_root);
        if reported_home != expected_home {
            return Err(AdapterError::AttachmentRejected(format!(
                "server reports Codex home {} but the managed root is {}",
                init.codex_home,
                self.data_root.display()
            )));
        }
        self.verify_server_version(&init, Some(&version))?;

        let incarnation = managed_incarnation(&registration, &provenance.incarnation_nonce);
        let identity = InstanceIdentity {
            product_key: PRODUCT_KEY.into(),
            registration,
            incarnation,
            label: self.config.label.clone(),
            store: StoreKind::Isolated,
        };
        let scope = ScopeEvidence {
            store: StoreKind::Isolated,
            store_id: crate::connection::store_id(&self.data_root),
            codex_home: expected_home,
        };
        let connection = CodexConnection::start(
            identity.clone(),
            Self::capabilities(),
            rpc,
            requests,
            scope,
            ConnectionConfig {
                approval_ttl: self.config.approval_ttl,
                read_only: false,
            },
            init,
        );
        Ok((
            AttachedInstance {
                identity,
                capabilities: connection.capabilities().clone(),
                features: whalerein_hub::SourceFeatures {
                    live_text: false,
                    live_reasoning: false,
                    tool_activity: true,
                    conversation_notices: false,
                    attachments: false,
                    history_exact: false,
                    questions_read: true,
                    questions_answer_continued: false,
                },
                connection,
            },
            guard,
        ))
    }

    async fn launch_managed(
        &self,
        binary: &Path,
        socket: &Path,
        registration: &str,
        guard: &mut LaunchGuard,
    ) -> Result<ManagedProvenance, AdapterError> {
        let _ = std::fs::remove_file(socket);
        let provenance_path = managed_provenance_path(&self.data_root);
        let nonce = new_nonce();
        let child = crate::transport::spawn_unix_app_server(
            binary,
            socket,
            &self.data_root,
            &managed_log_path(&self.data_root),
        )
        .map_err(|error| {
            AdapterError::AttachmentRejected(format!("could not launch Codex: {error}"))
        })?;
        let pid = child.id();
        guard.child = Some(Launched::Standard(child));
        let provenance = ManagedProvenance {
            registration: registration.to_string(),
            incarnation_nonce: nonce,
            pid,
            socket: socket.to_string_lossy().to_string(),
            codex_home: canonical_path(&self.data_root)
                .to_string_lossy()
                .to_string(),
            created_at_unix_ms: crate::identity::now_unix_ms(),
        };
        write_provenance(&provenance_path, &provenance).map_err(|error| {
            AdapterError::AttachmentRejected(format!("could not record provenance: {error}"))
        })?;
        Ok(provenance)
    }

    async fn attach_external(
        &self,
        candidate: &AgentCandidate,
        kind: EndpointKind,
    ) -> Result<(AttachedInstance, LaunchGuard), AdapterError> {
        let descriptor = kind.descriptor();
        let local = self.is_local(&descriptor);
        if (self.existing_only && matches!(kind, EndpointKind::Stdio(_)))
            || (local
                && !matches!(&kind, EndpointKind::ExternalUnix(path)
                if discovery::private_unix_socket(path)))
        {
            return Err(AdapterError::AttachmentRejected(
                "local Codex attachment requires an existing user-private App Server socket".into(),
            ));
        }
        let endpoint = self
            .external(&candidate.endpoint.descriptor)
            .ok_or_else(|| {
                AdapterError::AttachmentRejected(
                    "external endpoint is not explicitly configured".into(),
                )
            })?
            .clone();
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

        let mut guard = LaunchGuard::new();
        let parts = match &kind {
            #[cfg(unix)]
            EndpointKind::ExternalUnix(path) => {
                if !is_user_private(path) {
                    return Err(AdapterError::AttachmentRejected(
                        "external socket is not user-private".into(),
                    ));
                }
                crate::transport::connect_unix_socket(path)
                    .await
                    .map_err(|error| AdapterError::Transport(error.to_string()))?
            }
            #[cfg(not(unix))]
            EndpointKind::ExternalUnix(_) => return Err(AdapterError::Unsupported),
            EndpointKind::ExternalWs(url) => crate::transport::connect_tcp(url)
                .await
                .map_err(|error| AdapterError::Transport(error.to_string()))?,
            EndpointKind::Stdio(binary) => {
                if !binary.is_file() {
                    return Err(AdapterError::AttachmentRejected(
                        "external stdio binary does not exist".into(),
                    ));
                }
                let transport = crate::transport::spawn_stdio(binary, &endpoint.data_root)
                    .map_err(|error| AdapterError::Transport(error.to_string()))?;
                guard.child = Some(Launched::Tokio(Box::new(transport.child)));
                transport.parts
            }
            EndpointKind::ManagedUnix(_) => {
                return Err(AdapterError::AttachmentRejected(
                    "managed endpoint misrouted".into(),
                ))
            }
        };
        let (rpc, requests) =
            crate::rpc::RpcClient::start(parts.writer, parts.reader, self.config.request_timeout);
        let init = initialize(&rpc).await?;
        let reported_home = canonical_path(Path::new(&init.codex_home));
        let expected_home = canonical_path(&endpoint.data_root);
        if reported_home != expected_home {
            return Err(AdapterError::AttachmentRejected(format!(
                "server reports Codex home {} but the endpoint is configured for {}",
                init.codex_home,
                endpoint.data_root.display()
            )));
        }
        let account = if local {
            None
        } else {
            self.verify_server_version(&init, None)?;
            read_account(&rpc).await?
        };
        if let Some(expected) = &endpoint.expected_account {
            let matched = account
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
        let endpoint_instance = kind.path().and_then(socket_identity);
        let incarnation = external_incarnation(
            &registration,
            &descriptor,
            endpoint_instance.as_deref(),
            &init.user_agent,
            &init.codex_home,
        );
        let identity = InstanceIdentity {
            product_key: PRODUCT_KEY.into(),
            registration,
            incarnation,
            label: endpoint.label.clone(),
            store: expected_store.clone(),
        };
        let scope = ScopeEvidence {
            store: expected_store,
            store_id,
            codex_home: expected_home,
        };
        let capabilities = if local {
            [
                crate::types::OperationKind::ListSessions,
                crate::types::OperationKind::ReadHistory,
                crate::types::OperationKind::Watch,
            ]
            .into_iter()
            .collect()
        } else {
            Self::capabilities()
        };
        let connection = CodexConnection::start(
            identity.clone(),
            capabilities,
            rpc,
            requests,
            scope,
            ConnectionConfig {
                approval_ttl: self.config.approval_ttl,
                read_only: local,
            },
            init,
        );
        Ok((
            AttachedInstance {
                identity,
                capabilities: connection.capabilities().clone(),
                features: whalerein_hub::SourceFeatures {
                    live_text: false,
                    live_reasoning: false,
                    tool_activity: !local,
                    conversation_notices: false,
                    attachments: false,
                    history_exact: false,
                    questions_read: !local,
                    questions_answer_continued: false,
                },
                connection,
            },
            guard,
        ))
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
                "App Server did not report a verifiable release; it is not verifiable against the pinned {PINNED_VERSION}"
            )));
        };
        if version != PINNED_VERSION {
            return Err(AdapterError::AttachmentRejected(format!(
                "App Server release {version} is not the pinned {PINNED_VERSION}"
            )));
        }
        Ok(())
    }
}

fn canonical_path(path: &Path) -> PathBuf {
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
) -> Result<Option<protocol::AccountInfo>, AdapterError> {
    let result = rpc
        .request(protocol::method::ACCOUNT_READ, serde_json::json!({}))
        .await
        .map_err(|failure| AdapterError::Transport(failure.detail))?;
    let value = result.map_err(|error| AdapterError::Protocol(error.message))?;
    let account: protocol::AccountResult =
        serde_json::from_value(value).map_err(|error| AdapterError::Protocol(error.to_string()))?;
    Ok(account.account)
}

fn user_agent_version(user_agent: &str) -> Option<String> {
    let first = user_agent.split_whitespace().next()?;
    let (_, version) = first.split_once('/')?;
    // Keep the whole release token. Truncating at the first non-digit would
    // turn a prerelease or build suffix (0.130.0-alpha, 0.130.0+local) into the
    // pinned release and let the exact-pin gate accept an unverified build.
    let version = version.trim_end_matches([')', ',', ';']);
    (!version.is_empty() && version.chars().any(|character| character.is_ascii_digit()))
        .then(|| version.to_string())
}

#[cfg(unix)]
async fn wait_for_unix(
    socket: &Path,
    timeout: Duration,
) -> Result<crate::transport::TransportParts, AdapterError> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last = String::new();
    loop {
        match crate::transport::connect_unix_socket(socket).await {
            Ok(parts) => return Ok(parts),
            Err(error) => {
                last.clear();
                last.push_str(&error.to_string());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(AdapterError::Transport(format!(
                "managed App Server did not accept connections: {last}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(not(unix))]
async fn wait_for_unix(
    _socket: &Path,
    _timeout: Duration,
) -> Result<crate::transport::TransportParts, AdapterError> {
    Err(AdapterError::AttachmentRejected(
        "managed Unix sockets are supported on macOS and Linux only; Windows transport is not qualified"
            .into(),
    ))
}

/// Exposed for tests that need to synthesize a native request id shape.
pub fn json_request_id(value: i64) -> JsonId {
    JsonId::Number(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::OperationKind::{
        AnswerQuestion, Approve, Fork, Interrupt, QueueEdit, QueueList, QueuePromote, QueueRemove,
        Send, SetModel,
    };

    #[tokio::test]
    async fn existing_only_mode_never_discovers_or_launches_a_stdio_or_managed_agent() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("would-launch");
        let mut adapter = CodexAdapter::new(CodexAdapterConfig {
            binary: Some(binary.clone()),
            data_root: Some(directory.path().join("isolated")),
            externals: vec![ExternalEndpoint {
                label: "Stdio".into(),
                descriptor: EndpointKind::Stdio(binary).descriptor(),
                data_root: directory.path().into(),
                store_id: None,
                opt_in: true,
                expected_account: None,
            }],
            ..Default::default()
        });
        let old = adapter.discover().await.unwrap();
        adapter.existing_only = true;
        assert!(adapter.discover().await.unwrap().is_empty());
        for candidate in old {
            assert!(!adapter.can_start(&candidate));
            assert!(adapter.attach(&candidate).await.is_err());
        }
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
        for present in [Send, Interrupt, Fork, SetModel, Approve, AnswerQuestion] {
            assert!(capabilities.contains(&present));
        }
    }

    #[test]
    fn version_gate_accepts_only_the_pin_by_default() {
        let adapter = CodexAdapter::new(CodexAdapterConfig::default());
        assert!(adapter.supports_version(PINNED_VERSION));
        assert!(!adapter.supports_version("0.171.0-alpha.13.2"));
        let relaxed = CodexAdapter::new(CodexAdapterConfig {
            allow_unverified_version: true,
            ..CodexAdapterConfig::default()
        });
        assert!(relaxed.supports_version("0.171.0-alpha.13.2"));
    }

    #[test]
    fn default_root_is_product_scoped() {
        let adapter = CodexAdapter::new(CodexAdapterConfig::default());
        assert!(adapter.data_root().ends_with("codex"));
    }

    #[test]
    fn public_accessors_pin_the_protocol_surface() {
        assert_eq!(pinned_app_server_version(), PINNED_VERSION);
        assert!(verified_capabilities().contains(&"send"));
        assert!(absent_capabilities().contains(&"queue_list"));
        assert!(!verified_capabilities().contains(&"queue_list"));
        assert_eq!(json_request_id(9), JsonId::Number(9));
        assert_eq!(PRODUCT_KEY, "codex");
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
    fn version_gate_rejects_release_suffixes_in_the_reported_user_agent() {
        let adapter = CodexAdapter::new(CodexAdapterConfig::default());
        assert!(
            adapter
                .verify_server_version(&init("codex-app-server/0.130.0 (Mac OS; arm64)"), None)
                .is_ok(),
            "the exact pinned release in a normal user agent must pass"
        );
        for agent in [
            "codex-app-server/0.130.0-alpha",
            "codex-app-server/0.130.0.1",
            "codex-app-server/0.130.0+local",
            "codex-app-server/0.130.0beta",
        ] {
            assert!(
                adapter.verify_server_version(&init(agent), None).is_err(),
                "the exact pin gate must not truncate {agent:?} to 0.130.0"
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
            .verify_server_version(&init("garbage"), Some(PINNED_VERSION))
            .is_ok());
        let error = adapter
            .verify_server_version(&init("garbage"), Some("0.129.0"))
            .unwrap_err();
        assert!(format!("{error}").contains("0.129.0"));
        let error = adapter
            .verify_server_version(&init("garbage"), None)
            .expect_err("an unverifiable release must be rejected without an explicit opt-in");
        assert!(format!("{error}").contains("pinned"), "{error}");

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
    fn canonical_path_tolerates_missing_paths() {
        let missing = Path::new("/nonexistent/whalerein/codex");
        assert_eq!(canonical_path(missing), missing.to_path_buf());
        let directory = tempfile::tempdir().unwrap();
        let actual = directory.path().join("home");
        std::fs::create_dir(&actual).unwrap();
        let indirect = directory.path().join("home").join(".");
        assert_eq!(canonical_path(&indirect), canonical_path(&actual));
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

    #[tokio::test]
    async fn install_state_distinguishes_missing_unsupported_and_installed() {
        let directory = tempfile::tempdir().unwrap();

        let installed = CodexAdapter::new(CodexAdapterConfig {
            binary: Some(version_script(directory.path(), "codex-cli 0.130.0")),
            ..CodexAdapterConfig::default()
        });
        let (state, version) = installed.install_state().await;
        assert_eq!(state, InstallState::Installed);
        assert_eq!(version.as_deref(), Some("0.130.0"));

        let unsupported = CodexAdapter::new(CodexAdapterConfig {
            binary: Some(version_script(directory.path(), "codex-cli 0.129.0")),
            ..CodexAdapterConfig::default()
        });
        let (state, version) = unsupported.install_state().await;
        assert_eq!(state, InstallState::Unsupported);
        assert_eq!(version.as_deref(), Some("0.129.0"));

        let not_installed = CodexAdapter::new(CodexAdapterConfig {
            binary: Some(directory.path().join("missing-codex")),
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
        let wrong = version_script(&wrong_dir, "codex-cli 0.171.0");
        let supported = version_script(&supported_dir, &format!("codex-cli {PINNED_VERSION}"));
        let adapter = CodexAdapter::new(CodexAdapterConfig::default());

        assert_eq!(
            adapter
                .select_binary(vec![
                    directory.path().join("broken"),
                    wrong,
                    supported.clone()
                ])
                .await,
            Ok((supported, PINNED_VERSION.into()))
        );
    }

    #[tokio::test]
    async fn discovery_keeps_the_managed_candidate_when_codex_is_absent() {
        let directory = tempfile::tempdir().unwrap();
        let adapter = CodexAdapter::new(CodexAdapterConfig {
            binary: Some(directory.path().join("missing-codex")),
            data_root: Some(directory.path().join("managed-home")),
            ..CodexAdapterConfig::default()
        });
        let candidates = adapter.discover().await.unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].label, "Codex");
        assert_eq!(candidates[0].install, InstallState::NotInstalled);
        assert!(!candidates[0].live);
    }

    #[cfg(unix)]
    #[test]
    fn managed_data_root_is_canonicalized() {
        let directory = tempfile::tempdir().unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink(directory.path(), &link).unwrap();
        let adapter = CodexAdapter::new(CodexAdapterConfig {
            data_root: Some(link),
            ..Default::default()
        });
        assert_eq!(
            adapter.data_root(),
            directory.path().canonicalize().unwrap()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn launch_guard_kills_both_child_kinds() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("sleep");
        std::fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut guard = LaunchGuard::new();
        guard.child = Some(Launched::Standard(
            std::process::Command::new(&script).spawn().unwrap(),
        ));
        drop(guard);

        let mut command = tokio::process::Command::new(&script);
        command.kill_on_drop(true);
        let child = command.spawn().unwrap();
        let mut guard = LaunchGuard::new();
        guard.child = Some(Launched::Tokio(Box::new(child)));
        drop(guard);

        let empty = LaunchGuard::new();
        empty.disarm();
    }
}
