//! Live [`CoreBackend`] implementation over `crate::api::Core`.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::api::{
    AttachmentReference, Cancellation, CommandHandle, ComposerCommandInfo, ConnectionSnapshot,
    Core, CoreError, CoreResult, CreateSessionInput, DeliveryMode, DiagnosticsSnapshot,
    DirectoryPage, DownloadOutcome, DownloadProgress, DownloadRequest, ExportManifest, ForkOutcome,
    HostInfo, ModelCatalog, ObservationInterests, OutgoingAttachment, OutgoingMessageAttachments,
    OutgoingRemoteRef, PendingQueue, PendingQueueAction, QuestionAnswer, QuestionBatchInfo,
    RemoteFsCapabilities, SessionCapabilities, SessionKey, SessionList, SessionListRequest,
    SessionModel, SessionSummary, SourceInstance, WorkspaceSearchPage,
};
use crate::conversation::ConversationMessage;
use crate::history::{HistoryPage, HistoryPageRequest};
use tokio::sync::mpsc;

use super::{
    AttachmentDescriptor, AttachmentRequest, BoxFuture, CachedAgentLookup, CachedAttachment,
    CoreBackend, DraftDocument, HostMonitorSubscription, LiveActivityRegistrationRequest,
    PushRegistrationRequest, RetainedOperation, RetainedOperations, SendAttachments,
    SendFollowResult, SessionSubscription, ShellLoadOptions, ShellStatus,
};
use crate::app_state::error::AppError;
use crate::app_state::policy::{operation_status_name, PAIRING_DECISION_TIMEOUT_MS};
use crate::app_state::snapshot::{
    AppRemoteEntryKind, CloudAccountProfile, CloudAccountSessionInfo, CloudAuthAttemptInfo,
    CloudClientDeviceInfo, CloudClientDeviceState, CloudConnectOutcome, CloudDirectoryHostEntry,
    CloudHostAccess, CloudSnapshot, LastSessionRef, PushSnapshot, RecoverySignal,
};

/// Encrypted draft row that stores the composer attachment metadata.
fn draft_metadata_key(session_id: &str) -> String {
    format!("{session_id}{}", crate::drafts::ATTACHMENTS_KEY_SUFFIX)
}

fn cloud_attempt(value: crate::api::CloudAuthAttempt) -> CloudAuthAttemptInfo {
    CloudAuthAttemptInfo {
        url: value.url,
        attempt_id: value.attempt_id,
    }
}

fn cloud_account(value: crate::api::SignedInAccount) -> CloudAccountProfile {
    CloudAccountProfile {
        account_id: value.account.id,
        email: value.account.email,
        issuer: value.account.issuer,
        subject: value.account.subject,
        workspace_id: value.workspace.id,
    }
}

fn cloud_session(value: crate::api::AccountSessionInfo) -> CloudAccountSessionInfo {
    CloudAccountSessionInfo {
        session_id: value.session_id,
        instance_id: value.instance_id,
        expires_at: value.expires_at,
        state: value.state.as_str().to_owned(),
    }
}

fn cloud_directory_host(value: crate::api::AccountHost) -> CloudDirectoryHostEntry {
    CloudDirectoryHostEntry {
        host_id: value.host_id,
        display_name: value.display_name,
        agent_count: value.agent_count,
        connected_clients: value.connected_clients,
        summary_observed_at_unix_ms: value.summary_observed_at_unix_ms,
        summary_stale: value.summary_stale,
        enrolled: value.enrolled,
        online: value.online,
        presence: value.presence,
        observation: value.observation,
        enrollment_state: value.enrollment_state,
        pairing_eligible: value.pairing_eligible,
        device_access: value.device_access,
        // `CloudStore::snapshot` owns the final classification from these raw
        // fields; the wire record starts from the conservative default.
        access: CloudHostAccess::default(),
        // `ShellStore::snapshot` resolves the display state, online signal,
        // and removal affordance against this device's Host projection.
        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
    }
}

fn cloud_connect(value: crate::api::PairingOutcome) -> CloudConnectOutcome {
    CloudConnectOutcome {
        operation_id: value.operation_id,
        host_id: value.host_id,
        device_id: value.device_id,
        fingerprint: value.fingerprint,
    }
}

struct ActiveObservation {
    cancel: Cancellation,
    task: tokio::task::JoinHandle<()>,
}

/// Backend that drives the real Core instance.
#[derive(Clone)]
pub struct LiveCoreBackend {
    core: Arc<Core>,
    monitor: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    monitored: Arc<Mutex<Vec<String>>>,
    observation: Arc<tokio::sync::Mutex<Option<ActiveObservation>>>,
    /// Serializes draft document text/metadata row writes and reads so a
    /// concurrent save cannot land between the two rows (preventing a mixed
    /// old-text/new-metadata or new-text/old-metadata document). Controller
    /// draft revisions add latest-wins ordering on top of this containment.
    draft_write: Arc<tokio::sync::Mutex<()>>,
}

impl LiveCoreBackend {
    pub fn new(core: Arc<Core>) -> Self {
        Self {
            core,
            monitor: Arc::new(Mutex::new(None)),
            monitored: Arc::new(Mutex::new(Vec::new())),
            observation: Arc::new(tokio::sync::Mutex::new(None)),
            draft_write: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub fn core(&self) -> &Arc<Core> {
        &self.core
    }
}

fn recovery_signals(core: &Core) -> Vec<RecoverySignal> {
    let mut signals = Vec::new();
    if let Ok(pending) = core.pending_commands() {
        if !pending.is_empty() {
            signals.push(RecoverySignal::PendingCommands {
                count: pending.len().try_into().unwrap_or(u32::MAX),
            });
        }
    }
    if let Ok(Some(reason)) = core.cache_recovery_reason() {
        signals.push(RecoverySignal::CacheRebuild { reason });
    }
    if core.authorization_verification_pending().unwrap_or(false) {
        signals.push(RecoverySignal::AuthorizationVerificationPending);
    }
    if core
        .revocation_cleanup_requires_inspection()
        .unwrap_or(false)
    {
        signals.push(RecoverySignal::RevocationInspection);
    }
    if core
        .revoked_identity_retention_unverified()
        .unwrap_or(false)
    {
        signals.push(RecoverySignal::RevokedRetentionUnverified);
    }
    signals
}

impl CoreBackend for LiveCoreBackend {
    fn service(&self) -> crate::api::ClientService {
        self.core.client_config().service
    }

    fn pairing_preflight(
        &self,
        uri: &str,
    ) -> BoxFuture<'_, CoreResult<crate::api::InvitationPreflight>> {
        let uri = uri.to_owned();
        Box::pin(async move { self.core.pairing_preflight(&uri) })
    }

    fn load_shell(&self) -> BoxFuture<'_, CoreResult<ShellStatus>> {
        self.load_shell_with(ShellLoadOptions::default())
    }

    #[allow(private_interfaces)]
    fn load_shell_with(&self, options: ShellLoadOptions) -> BoxFuture<'_, CoreResult<ShellStatus>> {
        Box::pin(async move {
            // A network-capable shell read is also a retry point for a pending
            // push-registration journal, but the authoritative shell projection
            // must not wait for that control-plane round trip: a foreground
            // re-entry already pays one network RTT for the shell, and a slow
            // push gateway must not delay the authoritative read. The retry is
            // idempotent and best-effort (errors are ignored, exactly like
            // `network_restored`), so it runs in the background. The journal
            // stays pending until that retry settles, which means the `push`
            // projection in this particular snapshot may lag by one apply; the
            // next read or background reconcile publishes the converged state.
            // A local-only read must stay network-free before its first publish.
            if options.verify_remote_account {
                let core = Arc::clone(&self.core);
                tokio::spawn(async move {
                    let _ = core.retry_push_registration().await;
                });
            }
            let report = self
                .core
                .status_report_for_shell(options.verify_remote_account, options.probe_hosts)
                .await?;
            let status = report.status;
            let paired = self.core.is_paired();
            let current_cloud_session_id = self.core.current_cloud_session_id().ok().flatten();
            let signed_in = current_cloud_session_id.is_some();
            let mut hosts: Vec<HostInfo> = if status.can_read_hosts() {
                match report.probed_hosts {
                    // Reuse the device-access probe: settle it and cache it
                    // through the single Host-directory writer instead of
                    // issuing the second identical `/v1/hosts` read.
                    Some(probed) => {
                        self.core.persist_hosts(probed.clone()).await?;
                        probed
                    }
                    None if options.probe_hosts => self.core.hosts().await?,
                    // Cache-first: no network read, project the last directory.
                    None => self.core.cached_hosts().await?,
                }
            } else {
                // Signed-out, unpaired and revoked profiles never read the
                // directory; that was true before the dedupe and stays true.
                Vec::new()
            };
            // In Standalone mode, a Host removed locally via
            // `remove_standalone_host` may still exist on Access until revoked
            // there. Filter the shell projection to locally paired Hosts so
            // `refresh_shell` never resurrects a removed Host.
            if matches!(status.service, crate::api::ClientService::Standalone) {
                if let Some(config) = self.core.current_config() {
                    hosts.retain(|host| {
                        host.host_id == config.host_id
                            || config.host_fingerprints.contains_key(&host.host_id)
                            || config.host_grant_ids.contains_key(&host.host_id)
                    });
                }
            }
            let connections = hosts
                .iter()
                .filter_map(|host| self.core.connection_snapshot(&host.host_id))
                .collect();
            let default_host = status.default_host.clone();
            let last_session = self.core.last_session().ok().flatten();
            let service = match status.service {
                crate::api::ClientService::WhaleReinCloud => "whalerein_cloud",
                crate::api::ClientService::Standalone => "standalone",
            }
            .to_owned();
            let account_state = match status.account_state {
                crate::api::AccountState::NotApplicable => "not_applicable",
                crate::api::AccountState::SignedIn => "signed_in",
                crate::api::AccountState::SignedOut => "signed_out",
            }
            .to_owned();
            let device_access = match status.device_access {
                crate::api::DeviceAccess::Unpaired => "unpaired",
                crate::api::DeviceAccess::Ready => "ready",
                crate::api::DeviceAccess::RevocationPending => "revocation_pending",
                crate::api::DeviceAccess::Revoked => "revoked",
                crate::api::DeviceAccess::Unavailable => "unavailable",
                crate::api::DeviceAccess::SignInRequired => "sign_in_required",
            }
            .to_owned();
            let mut cloud = CloudSnapshot::default();
            if let Ok(Some(account)) = self.core.account_status() {
                cloud.account = Some(cloud_account(account));
            }
            cloud.logout_pending = self.core.account_logout_pending().unwrap_or(false);
            cloud.current_session_id = current_cloud_session_id;
            // A Standalone instance binds every locally paired Host to one
            // Access origin; the shell renders it on the host rows. Cloud rows
            // stay origin-less because a Cloud route is not a self-hosted
            // deployment.
            let access_origin =
                if paired && matches!(status.service, crate::api::ClientService::Standalone) {
                    self.core
                        .access_address()
                        .and_then(|address| {
                            crate::api::config::access_origin_with_policy(
                                &address,
                                self.core.transport_policy(),
                            )
                            .ok()
                        })
                        .map(|origin| origin.to_string())
                } else {
                    None
                };
            Ok(ShellStatus {
                paired,
                signed_in,
                hosts,
                recovery: recovery_signals(&self.core),
                default_host,
                last_session,
                connections,
                service,
                access_origin,
                config_path: status.config.to_string_lossy().into_owned(),
                data_dir: status.data_dir.to_string_lossy().into_owned(),
                testing_environment: status.testing_environment.map(str::to_owned),
                instance_id: status.instance_id,
                account_state,
                remote_signout_pending: status.remote_signout_pending,
                device_access,
                cloud,
                push: self
                    .core
                    .push_registration_status()
                    .await
                    .map(PushSnapshot::from)
                    .unwrap_or_default(),
            })
        })
    }

    fn cached_hosts(&self) -> BoxFuture<'_, CoreResult<Option<Vec<HostInfo>>>> {
        Box::pin(async move {
            if !self.core.is_paired() {
                // An unpaired profile has no Host directory to project and must
                // not open the cache: absence, not an error.
                return Ok(None);
            }
            self.core.cached_hosts().await.map(Some)
        })
    }

    fn reset_reconnect(&self, host_id: &str) -> BoxFuture<'_, CoreResult<()>> {
        let host_id = host_id.to_owned();
        Box::pin(async move {
            self.core.reset_reconnect(&host_id);
            Ok(())
        })
    }

    fn connect_host(&self, host_id: &str) -> BoxFuture<'_, CoreResult<ConnectionSnapshot>> {
        let host_id = host_id.to_owned();
        Box::pin(async move { self.core.connect_host(&host_id).await })
    }

    fn disconnect_host(&self, host_id: &str) {
        self.core.disconnect_host(host_id);
    }

    fn start_host_monitor(
        &self,
        host_ids: Vec<String>,
    ) -> BoxFuture<'_, CoreResult<HostMonitorSubscription>> {
        let core = (*self.core).clone();
        let monitor = Arc::clone(&self.monitor);
        let monitored = Arc::clone(&self.monitored);
        let mut hosts = Vec::new();
        for host_id in host_ids {
            if !host_id.is_empty() && !hosts.contains(&host_id) {
                hosts.push(host_id);
            }
        }
        Box::pin(async move {
            if let Some(task) = monitor.lock().expect("host monitor").take() {
                task.abort();
            }
            let previous = std::mem::take(&mut *monitored.lock().expect("monitored hosts"));
            for host_id in previous {
                // Only teardown Hosts that left the new scope. A foreground
                // resume re-enters the monitor with the same Host, and that
                // must keep its healthy WebSocket and Noise channel instead of
                // reconnecting from scratch; `reset_reconnect` probes it.
                if !hosts.contains(&host_id) {
                    core.disconnect_host(&host_id);
                }
            }
            let (sender, changes) = mpsc::channel(64);
            let (catalog_sender, catalog_changes) = mpsc::channel(64);
            if hosts.is_empty() {
                return Ok(HostMonitorSubscription {
                    changes,
                    catalog_changes: Some(catalog_changes),
                });
            }
            *monitored.lock().expect("monitored hosts") = hosts.clone();
            let scope = hosts.clone();
            let mut events = core.subscribe_connections();
            let mut catalog_events = core.subscribe_catalog_changes();
            let task = tokio::spawn(async move {
                // Seed any connection snapshot already active before subscribing
                // so the monitor never misses an already-connected Host.
                for host_id in &scope {
                    if let Some(snapshot) = core.connection_snapshot(host_id) {
                        if sender.send(snapshot).await.is_err() {
                            return;
                        }
                    }
                }
                for host_id in &scope {
                    let core = core.clone();
                    let host_id = host_id.clone();
                    tokio::spawn(async move {
                        // A failed probe is reported through the snapshot
                        // stream; it must not end the monitor.
                        let _ = core.connect_host(&host_id).await;
                    });
                }
                loop {
                    tokio::select! {
                        recv = events.recv() => match recv {
                            Ok(snapshot) if scope.contains(&snapshot.host_id) => {
                                if sender.send(snapshot).await.is_err() {
                                    return;
                                }
                            }
                            Ok(_) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                        },
                        recv = catalog_events.recv() => match recv {
                            Ok((host_id, version)) if scope.contains(&host_id) => {
                                let _ = catalog_sender.try_send((host_id, version));
                            }
                            Ok(_) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
                        },
                    }
                }
            });
            *monitor.lock().expect("host monitor") = Some(task);
            Ok(HostMonitorSubscription {
                changes,
                catalog_changes: Some(catalog_changes),
            })
        })
    }

    fn stop_host_monitor(&self) -> BoxFuture<'_, CoreResult<()>> {
        let core = (*self.core).clone();
        Box::pin(async move {
            if let Some(task) = self.monitor.lock().expect("host monitor").take() {
                task.abort();
            }
            for host_id in std::mem::take(&mut *self.monitored.lock().expect("monitored hosts")) {
                core.disconnect_host(&host_id);
            }
            Ok(())
        })
    }

    fn load_session_page(
        &self,
        request: &SessionListRequest,
    ) -> BoxFuture<'_, CoreResult<SessionList>> {
        let request = request.clone();
        // The app-state list owns its own cache-first paint (`apply_cached`)
        // before this read, so it must see a real Host failure: the public
        // `sessions_page` offline fallback would turn it into a synthetic
        // `source: "cache"` success that keeps `showing_cached` set without an
        // error, which the list policy read as a permanent "connecting" state.
        Box::pin(async move { self.core.sessions_page_remote(&request).await })
    }

    fn cached_sessions(&self, host_id: &str) -> BoxFuture<'_, CoreResult<Vec<SessionSummary>>> {
        let host_id = host_id.to_owned();
        Box::pin(async move { self.core.cached_sessions(&host_id) })
    }

    fn session_seen_marks(
        &self,
        host_id: &str,
    ) -> BoxFuture<'_, CoreResult<std::collections::HashMap<String, i64>>> {
        let host_id = host_id.to_owned();
        Box::pin(async move { self.core.session_seen_marks(&host_id) })
    }

    fn cached_session_agent(
        &self,
        host_id: &str,
        session_id: &str,
    ) -> BoxFuture<'_, CoreResult<CachedAgentLookup>> {
        let host_id = host_id.to_owned();
        let session_id = session_id.to_owned();
        Box::pin(async move {
            self.core
                .cached_session_agent(&host_id, &session_id)
                .map(|lookup| match lookup {
                    Some(agent_id) if !agent_id.is_empty() => CachedAgentLookup::Found(agent_id),
                    Some(_) | None => CachedAgentLookup::Absent,
                })
        })
    }

    fn mark_session_seen(
        &self,
        key: &SessionKey,
        seen_at_unix_ms: i64,
    ) -> BoxFuture<'_, CoreResult<()>> {
        let key = key.clone();
        Box::pin(async move { self.core.mark_session_seen(&key, seen_at_unix_ms) })
    }

    fn cached_session_capabilities(
        &self,
        key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Option<SessionCapabilities>>> {
        let key = key.clone();
        Box::pin(async move {
            Ok(self
                .core
                .cached_session(&key)?
                .and_then(|summary| summary.source_capabilities))
        })
    }

    fn load_session_capabilities(
        &self,
        key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Option<SessionCapabilities>>> {
        let key = key.clone();
        Box::pin(async move { Ok(self.core.get_session(&key).await?.source_capabilities) })
    }

    fn remote_fs_capabilities(
        &self,
        host_id: &str,
    ) -> BoxFuture<'_, CoreResult<RemoteFsCapabilities>> {
        let host_id = host_id.to_owned();
        Box::pin(async move { self.core.remote_fs_capabilities(&host_id).await })
    }

    fn list_directory(
        &self,
        host_id: &str,
        path: &str,
        include_hidden: bool,
        limit: u32,
        cursor: Option<&str>,
    ) -> BoxFuture<'_, CoreResult<DirectoryPage>> {
        let host_id = host_id.to_owned();
        let path = path.to_owned();
        let cursor = cursor.map(str::to_owned);
        Box::pin(async move {
            self.core
                .list_directory(&host_id, &path, include_hidden, limit, cursor.as_deref())
                .await
        })
    }

    fn search_workspace_files(
        &self,
        host_id: &str,
        root_path: &str,
        query: &str,
        limit: u32,
    ) -> BoxFuture<'_, CoreResult<WorkspaceSearchPage>> {
        let host_id = host_id.to_owned();
        let root_path = root_path.to_owned();
        let query = query.to_owned();
        Box::pin(async move {
            self.core
                .search_workspace_files(&host_id, &root_path, &query, limit)
                .await
        })
    }

    fn create_directory(
        &self,
        host_id: &str,
        parent_path: &str,
        name: &str,
    ) -> BoxFuture<'_, CoreResult<String>> {
        let host_id = host_id.to_owned();
        let parent_path = parent_path.to_owned();
        let name = name.to_owned();
        Box::pin(async move {
            self.core
                .create_directory(&host_id, &parent_path, &name)
                .await
        })
    }

    fn composer_commands(
        &self,
        key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Vec<ComposerCommandInfo>>> {
        let key = key.clone();
        Box::pin(async move { self.core.composer_commands(&key).await })
    }

    fn load_model_catalog(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<ModelCatalog>> {
        let key = key.clone();
        Box::pin(async move { self.core.list_session_models(&key).await })
    }

    fn cached_model_catalog(
        &self,
        host_id: &str,
        agent_id: &str,
    ) -> BoxFuture<'_, CoreResult<Option<ModelCatalog>>> {
        let host_id = host_id.to_owned();
        let agent_id = agent_id.to_owned();
        Box::pin(async move { self.core.cached_model_catalog(&host_id, &agent_id) })
    }

    fn save_model_catalog(
        &self,
        host_id: &str,
        agent_id: &str,
        catalog: &ModelCatalog,
    ) -> BoxFuture<'_, CoreResult<()>> {
        let host_id = host_id.to_owned();
        let agent_id = agent_id.to_owned();
        let catalog = catalog.clone();
        Box::pin(async move { self.core.save_model_catalog(&host_id, &agent_id, &catalog) })
    }

    fn save_model_catalog_for_session(
        &self,
        host_id: &str,
        session_id: &str,
        agent_id: &str,
        catalog: &ModelCatalog,
    ) -> BoxFuture<'_, CoreResult<bool>> {
        let host_id = host_id.to_owned();
        let session_id = session_id.to_owned();
        let agent_id = agent_id.to_owned();
        let catalog = catalog.clone();
        Box::pin(async move {
            self.core
                .save_model_catalog_for_session(&host_id, &session_id, &agent_id, &catalog)
        })
    }

    fn load_session_details(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<SessionSummary>> {
        let key = key.clone();
        Box::pin(async move { self.core.get_session(&key).await })
    }

    fn load_session_agents(&self, host_id: &str) -> BoxFuture<'_, CoreResult<Vec<SourceInstance>>> {
        let host_id = host_id.to_owned();
        Box::pin(async move {
            match self.core.list_sources(&host_id).await {
                Ok(catalog) => Ok(catalog.instances),
                // An offline Host still has the in-process checked catalog that
                // resolved these Agent names; use it instead of dropping display
                // metadata from the cached rows. A terminal answer (revocation,
                // authority closure, security or protocol mismatch) must surface
                // instead of being masked by a stale cached catalog.
                Err(error)
                    if error.is_retryable_transport()
                        || matches!(error, CoreError::HostOffline) =>
                {
                    self.core
                        .cached_sources(&host_id)
                        .map(|catalog| catalog.instances)
                        .ok_or(error)
                }
                Err(error) => Err(error),
            }
        })
    }

    fn load_session_create_agents(
        &self,
        host_id: &str,
    ) -> BoxFuture<'_, CoreResult<Vec<SourceInstance>>> {
        let host_id = host_id.to_owned();
        Box::pin(async move { self.core.session_create_agents(&host_id).await })
    }

    fn session_create_supported(&self, host_id: &str) -> BoxFuture<'_, CoreResult<bool>> {
        let host_id = host_id.to_owned();
        Box::pin(async move { self.core.session_create_supported(&host_id).await })
    }

    fn load_host_model_catalog(
        &self,
        host_id: &str,
        instance_id: Option<&str>,
    ) -> BoxFuture<'_, CoreResult<ModelCatalog>> {
        let host_id = host_id.to_owned();
        let instance_id = instance_id.map(str::to_owned);
        Box::pin(async move {
            self.core
                .list_models_in(&host_id, instance_id.as_deref())
                .await
        })
    }

    fn load_session_model_catalog(
        &self,
        key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<ModelCatalog>> {
        let key = key.clone();
        Box::pin(async move { self.core.list_session_models(&key).await })
    }

    fn read_session_model(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<SessionModel>> {
        let key = key.clone();
        Box::pin(async move { self.core.read_session_model(&key).await })
    }

    fn cached_session_model(
        &self,
        host_id: &str,
        session_id: &str,
    ) -> BoxFuture<'_, CoreResult<Option<SessionModel>>> {
        let host_id = host_id.to_owned();
        let session_id = session_id.to_owned();
        Box::pin(async move { self.core.cached_session_model(&host_id, &session_id) })
    }

    fn save_session_model(
        &self,
        host_id: &str,
        session_id: &str,
        model: &SessionModel,
    ) -> BoxFuture<'_, CoreResult<()>> {
        let host_id = host_id.to_owned();
        let session_id = session_id.to_owned();
        let model = model.clone();
        Box::pin(async move { self.core.save_session_model(&host_id, &session_id, &model) })
    }

    fn select_session_model(
        &self,
        key: &SessionKey,
        provider: &str,
        model: &str,
        effort: Option<&str>,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let key = key.clone();
        let provider = provider.to_owned();
        let model = model.to_owned();
        let effort = effort.map(str::to_owned);
        Box::pin(async move {
            self.core
                .select_session_model(&key, &provider, &model, effort.as_deref())
                .await
        })
    }

    fn create_session(
        &self,
        host_id: &str,
        input: CreateSessionInput,
        instance_id: Option<&str>,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let host_id = host_id.to_owned();
        let instance_id = instance_id.map(str::to_owned);
        Box::pin(async move {
            self.core
                .create_session_in(&host_id, input, instance_id.as_deref())
                .await
        })
    }

    fn fork_session(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<ForkOutcome>> {
        let key = key.clone();
        Box::pin(async move { self.core.fork_session_outcome(&key).await })
    }

    fn load_history(
        &self,
        key: &SessionKey,
        continuation: Option<String>,
    ) -> BoxFuture<'_, CoreResult<HistoryPage>> {
        let key = key.clone();
        Box::pin(async move {
            let mut request = HistoryPageRequest::new(key);
            if let Some(continuation) = continuation {
                request = request.continuation(continuation.parse()?);
            }
            self.core.history_page(&request).await
        })
    }

    fn load_cached_history(
        &self,
        key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Option<Vec<ConversationMessage>>>> {
        let key = key.clone();
        Box::pin(async move {
            let messages = self.core.cached_messages(&key)?;
            if !messages.is_empty() {
                return Ok(Some(messages));
            }
            Ok(Some(self.core.cached_recent_messages(&key)?))
        })
    }

    fn recover_send(
        &self,
        _key: &SessionKey,
        operation_id: &str,
    ) -> BoxFuture<'_, CoreResult<Option<SendFollowResult>>> {
        self.recover_retained_send(operation_id, true)
    }

    fn recover_retained_send(
        &self,
        operation_id: &str,
        follow: bool,
    ) -> BoxFuture<'_, CoreResult<Option<SendFollowResult>>> {
        let operation_id = operation_id.to_owned();
        Box::pin(async move {
            let operation = self.core.recover_send_operation(&operation_id).await?;
            let session = operation.target.clone();
            let receipt = operation.receipt.clone();
            if !follow {
                return Ok(Some(SendFollowResult {
                    operation_id,
                    session,
                    reply: None,
                    receipt,
                    message: None,
                    read_error: None,
                }));
            }
            let followed = self
                .core
                .follow_send_operation_with_content(operation, std::time::Duration::from_secs(30))
                .await?;
            Ok(Some(SendFollowResult {
                operation_id,
                session,
                reply: Some(followed.reply),
                receipt,
                message: followed.message,
                read_error: followed.read_error.map(AppError::from),
            }))
        })
    }

    fn read_history_message(
        &self,
        reference: &crate::history::MessageReference,
    ) -> BoxFuture<'_, CoreResult<ConversationMessage>> {
        let reference = reference.clone();
        Box::pin(async move { self.core.history_message(&reference).await })
    }

    fn load_cached_message_count(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<u32>> {
        let key = key.clone();
        Box::pin(async move {
            let mut messages = self.core.cached_messages(&key)?;
            if messages.is_empty() {
                messages = self.core.cached_recent_messages(&key)?;
            }
            Ok(u32::try_from(messages.len()).unwrap_or(u32::MAX))
        })
    }

    fn send_message(
        &self,
        key: &SessionKey,
        text: &str,
        delivery: DeliveryMode,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let operation_id = Core::new_command_id();
        self.send_message_with_operation_id(&operation_id, key, text, delivery)
    }

    fn send_message_with_operation_id(
        &self,
        operation_id: &str,
        key: &SessionKey,
        text: &str,
        delivery: DeliveryMode,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let operation_id = operation_id.to_owned();
        let key = key.clone();
        let text = text.to_owned();
        Box::pin(async move {
            let operation = self
                .core
                .submit_message_operation(&operation_id, &key, &text, delivery)
                .await?;
            operation.receipt.ok_or(CoreError::UnknownResult)
        })
    }

    fn send_message_with_attachments(
        &self,
        operation_id: &str,
        key: &SessionKey,
        text: &str,
        delivery: DeliveryMode,
        attachments: &SendAttachments,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let operation_id = operation_id.to_owned();
        let key = key.clone();
        let text = text.to_owned();
        let attachments = OutgoingMessageAttachments {
            local: attachments
                .local_uploads
                .iter()
                .map(|upload| OutgoingAttachment {
                    id: upload.id.clone(),
                    name: upload.name.clone(),
                    media_type: upload.media_type.clone(),
                    staging_path: upload.staging_path.clone(),
                    size_bytes: upload.size_bytes,
                    image: upload.kind.is_image(),
                })
                .collect(),
            remote_refs: attachments
                .remote_refs
                .iter()
                .map(|remote_ref| OutgoingRemoteRef {
                    path: remote_ref.full_path.clone(),
                    directory: remote_ref.kind == AppRemoteEntryKind::Directory,
                })
                .collect(),
        };
        Box::pin(async move {
            let operation = self
                .core
                .submit_message_operation_with_attachments(
                    &operation_id,
                    &key,
                    &text,
                    delivery,
                    &attachments,
                )
                .await?;
            operation.receipt.ok_or(CoreError::UnknownResult)
        })
    }

    fn load_queue(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<PendingQueue>> {
        let key = key.clone();
        Box::pin(async move { self.core.pending_queue(&key).await })
    }

    fn mutate_queue(
        &self,
        key: &SessionKey,
        item_id: &str,
        action: PendingQueueAction,
        text: &str,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let key = key.clone();
        let item_id = item_id.to_owned();
        let text = text.to_owned();
        Box::pin(async move {
            self.core
                .update_pending_queue(&key, &item_id, action, &text)
                .await
        })
    }

    fn interrupt(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let key = key.clone();
        Box::pin(async move { self.core.interrupt(&key).await })
    }

    fn wait_for_quiescence(
        &self,
        key: &SessionKey,
        timeout_ms: u64,
    ) -> BoxFuture<'_, CoreResult<crate::api::WaitObservation>> {
        let key = key.clone();
        Box::pin(async move { self.core.wait_session(&key, timeout_ms).await })
    }

    fn resolve_approval(
        &self,
        host_id: &str,
        approval_id: &str,
        approve: bool,
        digest: &[u8],
        version: i64,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let host_id = host_id.to_owned();
        let approval_id = approval_id.to_owned();
        let digest = digest.to_vec();
        Box::pin(async move {
            if approve {
                self.core
                    .approve(&host_id, &approval_id, &digest, version)
                    .await
            } else {
                self.core
                    .reject(&host_id, &approval_id, &digest, version)
                    .await
            }
        })
    }

    fn answer_questions(
        &self,
        key: &SessionKey,
        batch: &QuestionBatchInfo,
        answers: Vec<QuestionAnswer>,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let key = key.clone();
        let batch = batch.clone();
        Box::pin(async move { self.core.answer_question(&key, &batch, answers).await })
    }

    fn cancel_question(
        &self,
        key: &SessionKey,
        batch: &QuestionBatchInfo,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let key = key.clone();
        let batch = batch.clone();
        Box::pin(async move { self.core.cancel_question(&key, &batch).await })
    }

    fn refresh_questions(
        &self,
        key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<crate::api::QuestionView>> {
        let key = key.clone();
        Box::pin(async move {
            let mut collection = crate::observation::questions::QuestionCollection::new();
            let mut cursor = String::new();
            loop {
                let page = self.core.read_questions(&key, &cursor).await?;
                match collection.accept(page).map_err(|reason| {
                    CoreError::Security(format!("invalid question collection: {reason}"))
                })? {
                    Some(next) => cursor = next,
                    None => return Ok(collection.into_view()),
                }
            }
        })
    }

    fn refresh_approvals(
        &self,
        key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Vec<crate::api::ApprovalInfo>>> {
        let key = key.clone();
        Box::pin(async move {
            self.core
                .list_approvals(&key.host_id, &key.session_id)
                .await
        })
    }

    fn observe(
        &self,
        key: &SessionKey,
        interests: ObservationInterests,
    ) -> BoxFuture<'_, CoreResult<SessionSubscription>> {
        let core = (*self.core).clone();
        let key = key.clone();
        let active_observation = Arc::clone(&self.observation);
        Box::pin(async move {
            let mut slot = active_observation.lock().await;
            if let Some(previous) = slot.take() {
                previous.cancel.cancel();
                let _ = previous.task.await;
            }
            let cancel = Cancellation::new();
            let forwarding_cancel = cancel.clone();
            let mut observation = core
                .observe_session(&key, interests, cancel.clone())
                .await?;
            let (sender, events) = mpsc::channel(256);
            let task = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = sender.closed() => break,
                        event = observation.next_event() => {
                            let Some(event) = event else { break; };
                            // A new observe cancels this task while the old
                            // receiver may still be alive but undrained. Do not
                            // let a full subscription buffer pin the
                            // replacement task behind `sender.send`.
                            tokio::select! {
                                biased;
                                _ = forwarding_cancel.cancelled() => break,
                                sent = sender.send(event) => {
                                    if sent.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                observation.close().await;
            });
            *slot = Some(ActiveObservation { cancel, task });
            Ok(SessionSubscription { events })
        })
    }

    fn load_draft(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<Option<String>>> {
        let key = key.clone();
        Box::pin(async move { self.core.load_draft(&key.host_id, &key.session_id) })
    }

    fn save_draft(&self, key: &SessionKey, text: &str) -> BoxFuture<'_, CoreResult<()>> {
        let key = key.clone();
        let text = text.to_owned();
        Box::pin(async move { self.core.save_draft(&key.host_id, &key.session_id, &text) })
    }

    fn clear_draft(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<()>> {
        let key = key.clone();
        let draft_write = Arc::clone(&self.draft_write);
        Box::pin(async move {
            let _guard = draft_write.lock().await;
            self.core.clear_draft(&key.host_id, &key.session_id)?;
            let metadata_key = draft_metadata_key(&key.session_id);
            self.core.clear_draft(&key.host_id, &metadata_key)
        })
    }

    fn load_draft_document(
        &self,
        key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Option<DraftDocument>>> {
        let key = key.clone();
        let draft_write = Arc::clone(&self.draft_write);
        Box::pin(async move {
            let _guard = draft_write.lock().await;
            let text = self
                .core
                .load_draft(&key.host_id, &key.session_id)?
                .unwrap_or_default();
            let metadata_key = draft_metadata_key(&key.session_id);
            let metadata = self
                .core
                .load_draft(&key.host_id, &metadata_key)?
                .and_then(|json| serde_json::from_str::<DraftDocument>(&json).ok())
                .unwrap_or_default();
            let document = DraftDocument {
                text,
                remote_refs: metadata.remote_refs,
                local_uploads: metadata.local_uploads,
            };
            Ok((!document.is_empty()).then_some(document))
        })
    }

    fn save_draft_document(
        &self,
        key: &SessionKey,
        document: &DraftDocument,
    ) -> BoxFuture<'_, CoreResult<()>> {
        let key = key.clone();
        let document = document.clone();
        let draft_write = Arc::clone(&self.draft_write);
        Box::pin(async move {
            let _guard = draft_write.lock().await;
            self.core
                .save_draft(&key.host_id, &key.session_id, &document.text)?;
            let metadata_key = draft_metadata_key(&key.session_id);
            if document.remote_refs.is_empty() && document.local_uploads.is_empty() {
                return self.core.clear_draft(&key.host_id, &metadata_key);
            }
            let metadata = DraftDocument {
                text: String::new(),
                ..document
            };
            let json = serde_json::to_string(&metadata)
                .map_err(|_| CoreError::Internal("draft metadata encoding failed".into()))?;
            self.core.save_draft(&key.host_id, &metadata_key, &json)
        })
    }

    fn save_outbox_entry(
        &self,
        entry: &crate::app_state::stores::outbox::OutboxEntry,
    ) -> BoxFuture<'_, CoreResult<()>> {
        let entry = entry.clone();
        Box::pin(async move {
            let payload = serde_json::to_vec(&entry)
                .map_err(|_| CoreError::Internal("outbox encoding failed".into()))?;
            self.core.save_outbox_payload(
                &entry.client_id,
                &entry.session.host_id,
                &entry.session.session_id,
                &payload,
                entry.created_at_unix_ms,
            )
        })
    }

    fn delete_outbox_entry(&self, client_id: &str) -> BoxFuture<'_, CoreResult<()>> {
        let client_id = client_id.to_owned();
        Box::pin(async move { self.core.delete_outbox_payload(&client_id) })
    }

    fn load_outbox_entries(
        &self,
    ) -> BoxFuture<'_, CoreResult<Vec<crate::app_state::stores::outbox::OutboxEntry>>> {
        Box::pin(async move {
            let rows = self.core.load_outbox_payloads()?;
            let mut entries = Vec::with_capacity(rows.len());
            for row in rows {
                match serde_json::from_slice::<crate::app_state::stores::outbox::OutboxEntry>(
                    &row.payload,
                ) {
                    Ok(entry) => entries.push(entry),
                    Err(_) => {
                        let _ = self.core.delete_outbox_payload(&row.client_id);
                    }
                }
            }
            Ok(entries)
        })
    }

    fn has_send_record(&self, operation_id: &str) -> bool {
        self.core.has_send_record(operation_id)
    }

    fn create_preference(
        &self,
        host_id: &str,
    ) -> BoxFuture<'_, CoreResult<Option<(String, String)>>> {
        let host_id = host_id.to_owned();
        Box::pin(async move { self.core.create_preference(&host_id) })
    }

    fn save_create_preference(
        &self,
        host_id: &str,
        agent_id: &str,
        cwd: &str,
    ) -> BoxFuture<'_, CoreResult<()>> {
        let host_id = host_id.to_owned();
        let agent_id = agent_id.to_owned();
        let cwd = cwd.to_owned();
        Box::pin(async move { self.core.save_create_preference(&host_id, &agent_id, &cwd) })
    }

    fn forget_device(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async move { self.core.forget_device() })
    }

    fn forget_local_device(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async move { self.core.forget_local_device() })
    }

    fn revoke_device(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async move { self.core.revoke().await.map(|_| ()) })
    }

    fn revoke_cloud_host(&self, host_id: &str) -> BoxFuture<'_, CoreResult<String>> {
        let host_id = host_id.to_owned();
        Box::pin(async move {
            let outcome = self.core.revoke_cloud(&host_id).await?;
            Ok(match outcome.state {
                crate::api::CloudRevocationState::Revoked => "revoked",
                crate::api::CloudRevocationState::RevocationPending => "revocation_pending",
            }
            .to_owned())
        })
    }

    fn remove_standalone_host(&self, host_id: &str) -> BoxFuture<'_, CoreResult<()>> {
        let host_id = host_id.to_owned();
        Box::pin(async move { self.core.remove_standalone_host(&host_id).await })
    }

    fn cloud_auth_start(&self) -> BoxFuture<'_, CoreResult<CloudAuthAttemptInfo>> {
        Box::pin(async move { self.core.cloud_auth_start().await.map(cloud_attempt) })
    }

    fn cloud_environment(&self) -> Option<String> {
        self.core.cloud_environment()
    }

    fn cloud_auth_start_android(
        &self,
        environment: &str,
    ) -> BoxFuture<'_, CoreResult<CloudAuthAttemptInfo>> {
        let environment = environment.to_owned();
        Box::pin(async move {
            let _ = environment;
            self.core
                .cloud_auth_start_android()
                .await
                .map(cloud_attempt)
        })
    }

    fn cloud_auth_has_pending_attempt(&self) -> BoxFuture<'_, CoreResult<bool>> {
        Box::pin(async move { self.core.cloud_auth_has_pending_attempt().await })
    }

    fn cloud_auth_recover(&self) -> BoxFuture<'_, CoreResult<CloudAccountProfile>> {
        Box::pin(async move { self.core.cloud_auth_recover().await.map(cloud_account) })
    }

    fn cloud_auth_complete(
        &self,
        callback_url: &str,
    ) -> BoxFuture<'_, CoreResult<CloudAccountProfile>> {
        let callback_url = callback_url.to_owned();
        Box::pin(async move {
            self.core
                .cloud_auth_complete(&callback_url)
                .await
                .map(cloud_account)
        })
    }

    fn cloud_auth_cancel(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async move { self.core.cloud_auth_cancel().await })
    }

    fn refresh_cloud_account(&self) -> BoxFuture<'_, CoreResult<CloudAccountProfile>> {
        Box::pin(async move { self.core.refresh_account_status().await.map(cloud_account) })
    }

    fn cloud_sign_out(&self) -> BoxFuture<'_, CoreResult<bool>> {
        Box::pin(async move { self.core.logout().await })
    }

    fn cloud_account_sessions(&self) -> BoxFuture<'_, CoreResult<Vec<CloudAccountSessionInfo>>> {
        Box::pin(async move {
            let sessions = self.core.cloud_account_sessions().await?;
            Ok(sessions.into_iter().map(cloud_session).collect())
        })
    }

    fn cloud_revoke_session(&self, session_id: &str) -> BoxFuture<'_, CoreResult<String>> {
        let session_id = session_id.to_owned();
        Box::pin(async move {
            Ok(self
                .core
                .revoke_cloud_account_session(&session_id)
                .await?
                .as_str()
                .to_owned())
        })
    }

    fn cloud_revoke_all_sessions(&self) -> BoxFuture<'_, CoreResult<String>> {
        Box::pin(async move {
            Ok(self
                .core
                .revoke_all_cloud_account_sessions()
                .await?
                .as_str()
                .to_owned())
        })
    }

    fn cloud_directory(&self) -> BoxFuture<'_, CoreResult<Vec<CloudDirectoryHostEntry>>> {
        Box::pin(async move {
            let hosts = self.core.account_hosts().await?;
            // The directory is the authoritative route source, so this one read
            // also reconciles the active profile's Access route: a Host that
            // migrated nodes retires its stale WebSocket, resets its backoff and
            // dials the new route in the background. This is a best-effort side
            // effect of a successful directory read; a local config failure must
            // not turn a valid directory answer into a failed read.
            let _ = self.core.reconcile_directory_routes(&hosts).await;
            let names: Vec<(String, String)> = hosts
                .iter()
                .filter(|host| !host.display_name.trim().is_empty())
                .map(|host| (host.host_id.clone(), host.display_name.clone()))
                .collect();
            self.core.cache_host_display_names(&names);
            let core = Arc::clone(&self.core);
            tokio::spawn(async move {
                let _ = core.probe_and_report_node_quality(false).await;
            });
            Ok(hosts.into_iter().map(cloud_directory_host).collect())
        })
    }

    fn cloud_devices(&self) -> BoxFuture<'_, CoreResult<(Vec<CloudClientDeviceInfo>, u32, u32)>> {
        Box::pin(async move {
            let directory = self.core.cloud_devices().await?;
            let devices = directory
                .clients
                .into_iter()
                .map(|client| CloudClientDeviceInfo {
                    client_id: client.client_id,
                    device_name: client.device_name,
                    platform: client.platform,
                    state: client.state,
                    created_at: client.created_at,
                    last_seen_at: client.last_seen_at,
                    is_current: client.is_current,
                    // Projected from `state` by `CloudStore::snapshot`.
                    state_kind: CloudClientDeviceState::default(),
                })
                .collect();
            Ok((devices, directory.limit, directory.active_count))
        })
    }

    fn revoke_cloud_device(&self, client_id: &str) -> BoxFuture<'_, CoreResult<String>> {
        let client_id = client_id.to_owned();
        Box::pin(async move {
            let outcome = self.core.revoke_cloud_device(&client_id).await?;
            let state = match outcome.state {
                crate::api::CloudRevocationState::Revoked => "revoked",
                crate::api::CloudRevocationState::RevocationPending => "revocation_pending",
            };
            Ok(state.to_owned())
        })
    }

    fn remove_cloud_host(&self, host_id: &str) -> BoxFuture<'_, CoreResult<String>> {
        let host_id = host_id.to_owned();
        Box::pin(async move { self.core.remove_cloud_host(&host_id).await })
    }

    fn connect_cloud(&self, host_id: &str) -> BoxFuture<'_, CoreResult<CloudConnectOutcome>> {
        let host_id = host_id.to_owned();
        Box::pin(async move { self.core.connect_cloud(&host_id).await.map(cloud_connect) })
    }

    fn set_push_registration(
        &self,
        registration: PushRegistrationRequest,
    ) -> BoxFuture<'_, CoreResult<PushSnapshot>> {
        Box::pin(async move {
            let input = crate::api::PushRegistrationInput {
                platform: registration.platform.into(),
                bundle_id: registration.bundle_id,
                environment: registration.environment.into(),
                device_token: registration.device_token,
                push_to_start_token: registration.push_to_start_token,
                preferences: registration.preferences.into(),
            };
            self.core.set_push_registration(input).await.map(Into::into)
        })
    }

    fn clear_push_registration(&self) -> BoxFuture<'_, CoreResult<PushSnapshot>> {
        Box::pin(async move { self.core.clear_push_registration().await.map(Into::into) })
    }

    fn set_live_activity_registration(
        &self,
        binding: LiveActivityRegistrationRequest,
    ) -> BoxFuture<'_, CoreResult<PushSnapshot>> {
        Box::pin(async move {
            let input = crate::api::LiveActivityRegistrationInput {
                host_id: binding.session.host_id,
                route_key: binding.route_key,
                activity_token: binding.activity_token,
                started_at_unix_ms: binding.started_at_unix_ms,
            };
            self.core
                .set_live_activity_registration(input)
                .await
                .map(Into::into)
        })
    }

    fn retry_push_registration(&self) -> BoxFuture<'_, CoreResult<PushSnapshot>> {
        Box::pin(async move { self.core.retry_push_registration().await.map(Into::into) })
    }

    fn cleanup_push_registration(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async move {
            self.core.cleanup_push_registration().await;
            Ok(())
        })
    }

    fn select_default_host(&self, host_id: &str) -> BoxFuture<'_, CoreResult<()>> {
        let host_id = host_id.to_owned();
        Box::pin(async move { self.core.select_default_host(&host_id).await })
    }

    fn set_last_session(&self, session: LastSessionRef) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async move { self.core.set_last_session(&session) })
    }

    fn clear_last_session(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async move { self.core.clear_last_session() })
    }

    fn load_diagnostics(&self) -> BoxFuture<'_, CoreResult<DiagnosticsSnapshot>> {
        Box::pin(async move { self.core.diagnostics_snapshot() })
    }

    fn refresh_diagnostics(&self) -> BoxFuture<'_, CoreResult<DiagnosticsSnapshot>> {
        Box::pin(async move { self.core.refresh_diagnostics() })
    }

    fn clear_diagnostics(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async move { self.core.clear_diagnostics() })
    }

    fn export_diagnostics(&self, path: &str) -> BoxFuture<'_, CoreResult<ExportManifest>> {
        let path = path.to_owned();
        Box::pin(async move { self.core.export_diagnostics(Path::new(&path)) })
    }

    fn download_attachment(
        &self,
        request: AttachmentRequest,
        progress: mpsc::UnboundedSender<DownloadProgress>,
        cancellation: Cancellation,
    ) -> BoxFuture<'_, CoreResult<DownloadOutcome>> {
        let core = (*self.core).clone();
        Box::pin(async move {
            let mut download = DownloadRequest::new(
                AttachmentReference::new(request.key, request.reference),
                request.destination,
            );
            if let Some(name) = request.file_name {
                download = download.file_name(name);
            }
            if request.overwrite {
                download = download.overwrite(true);
            }
            core.download_attachment(download, &cancellation, move |update| {
                let _ = progress.send(update);
            })
            .await
        })
    }

    fn describe_attachment(
        &self,
        key: &SessionKey,
        reference: &str,
    ) -> BoxFuture<'_, CoreResult<AttachmentDescriptor>> {
        let core = (*self.core).clone();
        let reference = AttachmentReference::new(key.clone(), reference);
        Box::pin(async move {
            let descriptor = core.attachment_metadata(&reference).await?;
            Ok(AttachmentDescriptor {
                name: descriptor.name,
                media_type: descriptor.media_type,
                size: descriptor.size,
                available: descriptor.available,
            })
        })
    }

    fn attachment_cache_dir(&self) -> Option<std::path::PathBuf> {
        self.core
            .attachment_cache_dir()
            .map(std::path::Path::to_path_buf)
    }

    fn cached_attachments(&self) -> CoreResult<Vec<CachedAttachment>> {
        Ok(self
            .core
            .cached_attachments()?
            .into_iter()
            .map(|record| CachedAttachment {
                session: SessionKey {
                    host_id: record.host_id.clone(),
                    session_id: record.session_id.clone(),
                },
                cache_key: record.cache_key,
                media_type: record.media_type,
                ext: record.ext,
                bytes: record.bytes,
                sha256: record.sha256,
                local_path: record.local_path,
                last_accessed_unix_ms: record.last_accessed_unix_ms,
            })
            .collect())
    }

    fn record_cached_attachment(&self, record: &CachedAttachment) -> CoreResult<()> {
        self.core
            .record_cached_attachment(&crate::api::AttachmentCacheWrite {
                host_id: record.session.host_id.clone(),
                session_id: record.session.session_id.clone(),
                cache_key: record.cache_key.clone(),
                ext: record.ext.clone(),
                media_type: record.media_type.clone(),
                bytes: record.bytes,
                sha256: record.sha256.clone(),
            })
    }

    fn touch_cached_attachment(&self, key: &SessionKey, cache_key: &str) -> CoreResult<()> {
        self.core.touch_cached_attachment(key, cache_key)
    }

    fn forget_cached_attachment(&self, key: &SessionKey, cache_key: &str) -> CoreResult<()> {
        self.core.forget_cached_attachment(key, cache_key)
    }

    fn clear_cached_attachments_for_hosts(&self, hosts: &[String]) -> CoreResult<()> {
        self.core.clear_cached_attachments_for_hosts(hosts)
    }

    fn clear_cached_attachments(&self) -> CoreResult<()> {
        self.core.clear_cached_attachments()
    }

    fn load_retained_operations(&self) -> BoxFuture<'_, CoreResult<RetainedOperations>> {
        Box::pin(async move {
            let retained = self
                .core
                .send_operations()?
                .into_iter()
                .map(|operation| RetainedOperation {
                    operation_id: operation.operation_id,
                    kind: "send".to_owned(),
                    host_id: Some(operation.target.host_id),
                    session_id: Some(operation.target.session_id),
                    status: operation
                        .receipt
                        .as_ref()
                        .map(|receipt| operation_status_name(receipt.status))
                        .unwrap_or("submitted")
                        .to_owned(),
                    receipt: operation.receipt,
                })
                .collect();
            let mut pending: Vec<RetainedOperation> = Vec::new();
            if let Some((operation_id, host_id)) = self.core.pending_standalone_pairing()? {
                pending.push(RetainedOperation {
                    operation_id,
                    kind: "pairing".to_owned(),
                    host_id: Some(host_id),
                    session_id: None,
                    status: "submitted".to_owned(),
                    receipt: None,
                });
            }
            for command in self.core.pending_commands()? {
                pending.push(RetainedOperation {
                    operation_id: command.request_id.clone(),
                    kind: "control".to_owned(),
                    host_id: Some(command.host_id),
                    session_id: None,
                    status: operation_status_name(command.status).to_owned(),
                    receipt: Some(CommandHandle {
                        request_id: command.request_id,
                        command_id: command.command_id,
                        status: command.status,
                        message_id: None,
                        delivery_id: None,
                        model_selection: None,
                        lifecycle_receipt: None,
                        question_receipt: None,
                    }),
                });
            }
            pending.sort_by(|left, right| left.operation_id.cmp(&right.operation_id));
            Ok(RetainedOperations { retained, pending })
        })
    }

    fn recover_pending_command(
        &self,
        operation_id: &str,
    ) -> BoxFuture<'_, CoreResult<RetainedOperation>> {
        let operation_id = operation_id.to_owned();
        Box::pin(async move {
            if self.core.has_standalone_pairing_operation(&operation_id)? {
                let outcome = self.core.recover_standalone_pairing(&operation_id).await?;
                return Ok(RetainedOperation {
                    operation_id,
                    kind: "pairing".to_owned(),
                    host_id: Some(outcome.host_id),
                    session_id: None,
                    status: "confirmed".to_owned(),
                    receipt: None,
                });
            }
            let host_id = self
                .core
                .pending_commands()?
                .into_iter()
                .find(|command| command.request_id == operation_id)
                .map(|command| command.host_id);
            let handle = self.core.recover_pending_command(&operation_id).await?;
            Ok(RetainedOperation {
                operation_id,
                kind: "control".to_owned(),
                host_id,
                session_id: None,
                status: operation_status_name(handle.status).to_owned(),
                receipt: Some(handle),
            })
        })
    }

    fn pair_standalone(
        &self,
        invitation: &str,
        prompt: mpsc::UnboundedSender<crate::api::PairingPrompt>,
        mut decision: mpsc::UnboundedReceiver<crate::api::PairingDecision>,
    ) -> BoxFuture<'_, CoreResult<crate::api::PairingOutcome>> {
        let core = Arc::clone(&self.core);
        let invitation = invitation.to_owned();
        Box::pin(async move {
            // Core's decision callback is synchronous, so the attempt runs on
            // its own thread and runtime: the callback can block for the
            // decision without occupying a shared worker, and the app-state
            // dispatch path never waits on it.
            let (decisions, pending) = std::sync::mpsc::channel();
            let forwarder = tokio::spawn(async move {
                while let Some(decision) = decision.recv().await {
                    if decisions.send(decision).is_err() {
                        break;
                    }
                }
            });
            let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
            let (sender, receiver) = tokio::sync::oneshot::channel();
            std::thread::Builder::new()
                .name("whalerein-pairing".to_owned())
                .spawn(move || {
                    let result = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => runtime.block_on(async move {
                            let mut cancelled = cancelled;
                            tokio::select! {
                                biased;
                                _ = &mut cancelled => Err(CoreError::Cancelled),
                                result = core.connect_standalone(&invitation, move |value| {
                                    let _ = prompt.send(value.clone());
                                    pending
                                        .recv_timeout(Duration::from_millis(
                                            PAIRING_DECISION_TIMEOUT_MS,
                                        ))
                                        .unwrap_or_else(|_| {
                                            crate::api::PairingDecision::reject()
                                        })
                                }) => result,
                            }
                        }),
                        Err(_) => Err(CoreError::Internal("pairing runtime unavailable".into())),
                    };
                    let _ = sender.send(result);
                })
                .map_err(|_| CoreError::Internal("pairing thread unavailable".into()))?;
            // Holding the sender cancels the Core attempt if this future is
            // dropped, for example when the controller aborts a pairing.
            let result = receiver
                .await
                .map_err(|_| CoreError::Internal("pairing thread stopped".into()));
            drop(cancel);
            forwarder.abort();
            result?
        })
    }
}

/// Construct a backend from an already-open Core instance.
pub fn live_backend(core: Arc<Core>) -> Arc<dyn CoreBackend> {
    Arc::new(LiveCoreBackend::new(core))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{
        ClientConfig, ClientService, MemorySecretStore, ObservationInterests, QuestionAnswer,
        QuestionBatchInfo,
    };

    fn fixture() -> (tempfile::TempDir, LiveCoreBackend, SessionKey) {
        let dir = tempfile::tempdir().expect("temp dir");
        let data_dir = dir.path().join("state");
        std::fs::create_dir_all(&data_dir).expect("data dir");
        let config_path = dir.path().join("client.toml");
        let config = ClientConfig::new(ClientService::Standalone, &data_dir);
        Core::write_config(&config_path, &config).expect("config");
        let core = Core::open(&config_path, Arc::new(MemorySecretStore::new())).expect("core");
        let key = SessionKey {
            host_id: "host-1".to_owned(),
            session_id: "session-1".to_owned(),
        };
        (dir, LiveCoreBackend::new(Arc::new(core)), key)
    }

    fn question_page(
        epoch: &str,
        revision: u64,
        batch_id: &str,
        next_cursor: &str,
        complete: bool,
    ) -> whalerein_proto::QuestionPage {
        whalerein_proto::QuestionPage {
            batches: vec![whalerein_proto::QuestionBatch {
                session_id: "session-1".into(),
                batch_id: batch_id.into(),
                source_epoch: epoch.into(),
                version: 1,
                digest: vec![7; 32],
                phase: whalerein_proto::QuestionPhase::QuestionOpen as i32,
                questions: vec![whalerein_proto::QuestionItem {
                    id: "q".into(),
                    question: format!("Question {batch_id}"),
                    ..Default::default()
                }],
                answerable: true,
                content_unavailable: false,
            }],
            next_cursor: next_cursor.into(),
            stamp: Some(whalerein_proto::QuestionStamp {
                observation_epoch: epoch.into(),
                revision,
            }),
            complete,
        }
    }

    async fn paired_backend() -> (
        tempfile::TempDir,
        LiveCoreBackend,
        SessionKey,
        crate::api::test_support::FakeAccess,
    ) {
        use crate::api::test_support::FakeAccess;
        use crate::api::PairingDecision;

        let access = FakeAccess::start().await;
        let (dir, backend, key) = fixture();
        backend
            .core()
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .expect("pair fake Host");
        (dir, backend, key, access)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_backend_preflights_and_removes_one_standalone_host() {
        let (_dir, backend, _key, access) = paired_backend().await;
        let invitation = access.pairing_uri();
        let preflight = backend
            .pairing_preflight(&invitation)
            .await
            .expect("live preflight");
        assert_eq!(preflight.host_id, "host-1");
        // The fake Access fixture is a loopback plaintext origin.
        assert!(preflight.is_insecure_http);
        assert!(preflight.is_local_network);
        assert!(preflight.conflicts_with_bound_origin.is_none());
        assert!(backend.pairing_preflight("not a link").await.is_err());

        assert!(matches!(
            backend.remove_standalone_host("host-missing").await,
            Err(CoreError::NotFound(_))
        ));
        backend
            .remove_standalone_host("host-1")
            .await
            .expect("remove the only Host");
        assert!(!backend.core().is_paired());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_questions_rejects_a_non_progressing_cursor() {
        let (_dir, backend, key, access) = paired_backend().await;
        access.host.lock().unwrap().question_pages = std::collections::VecDeque::from([
            question_page("epoch-1", 1, "batch-1", "cursor-1", false),
            question_page("epoch-1", 1, "batch-2", "cursor-1", false),
            question_page("epoch-1", 1, "batch-3", "", true),
        ]);
        let result = backend.refresh_questions(&key).await;
        assert!(
            matches!(result, Err(CoreError::Security(_))),
            "a repeated question cursor must not become a current collection: {result:?}"
        );
        assert_eq!(
            access.host.lock().unwrap().question_reads,
            2,
            "the repeated continuation is refused without reading the next page"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_questions_rejects_mixed_question_stamps() {
        let (_dir, backend, key, access) = paired_backend().await;
        access.host.lock().unwrap().question_pages = std::collections::VecDeque::from([
            question_page("epoch-1", 1, "batch-1", "cursor-1", false),
            question_page("epoch-1", 2, "batch-2", "", true),
        ]);
        let result = backend.refresh_questions(&key).await;
        assert!(
            matches!(result, Err(CoreError::Security(_))),
            "pages with different stamps must not become one current collection: {result:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_questions_rejects_an_incomplete_page_without_a_cursor() {
        let (_dir, backend, key, access) = paired_backend().await;
        access.host.lock().unwrap().question_pages =
            std::collections::VecDeque::from([question_page("epoch-1", 1, "batch-1", "", false)]);
        let result = backend.refresh_questions(&key).await;
        assert!(
            matches!(result, Err(CoreError::Security(_))),
            "an incomplete question page without a continuation is not a complete collection: {result:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_questions_rejects_a_missing_stamp() {
        let (_dir, backend, key, access) = paired_backend().await;
        let mut page = question_page("epoch-1", 1, "batch-1", "", true);
        page.stamp = None;
        access.host.lock().unwrap().question_pages = std::collections::VecDeque::from([page]);
        let result = backend.refresh_questions(&key).await;
        assert!(
            matches!(result, Err(CoreError::Security(_))),
            "a question page without a source stamp cannot become a current collection: {result:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_questions_rejects_duplicate_batches_across_pages() {
        let (_dir, backend, key, access) = paired_backend().await;
        access.host.lock().unwrap().question_pages = std::collections::VecDeque::from([
            question_page("epoch-1", 1, "batch-1", "cursor-1", false),
            question_page("epoch-1", 1, "batch-1", "", true),
        ]);
        let result = backend.refresh_questions(&key).await;
        assert!(
            matches!(result, Err(CoreError::Security(_))),
            "a duplicate question batch across pages must not be installed twice: {result:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_questions_installs_a_complete_same_stamp_collection() {
        let (_dir, backend, key, access) = paired_backend().await;
        access.host.lock().unwrap().question_pages = std::collections::VecDeque::from([
            question_page("epoch-1", 1, "batch-1", "cursor-1", false),
            question_page("epoch-1", 1, "batch-2", "", true),
        ]);
        let view = backend
            .refresh_questions(&key)
            .await
            .expect("a complete same-stamp collection");
        assert_eq!(view.freshness, crate::api::QuestionFreshness::Current);
        assert_eq!(view.stamp.as_ref().map(|stamp| stamp.revision), Some(1));
        assert_eq!(
            view.batches
                .iter()
                .map(|batch| batch.batch_id.as_str())
                .collect::<Vec<_>>(),
            ["batch-1", "batch-2"]
        );
        assert_eq!(access.host.lock().unwrap().question_reads, 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn load_session_agents_does_not_mask_revocation_with_cached_agents() {
        let (_dir, backend, _key, _access) = paired_backend().await;
        let before = backend
            .load_session_agents("host-1")
            .await
            .expect("initial agent catalog");
        assert!(!before.is_empty(), "fixture Host has visible Agents");
        backend.revoke_device().await.expect("revoke device");
        let result = backend.load_session_agents("host-1").await;
        assert!(
            matches!(result, Err(CoreError::NotPaired | CoreError::Revoked)),
            "a revoked device must not be served the cached Host catalog: {result:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn load_session_agents_uses_the_cached_catalog_only_while_offline() {
        let (_dir, backend, _key, access) = paired_backend().await;
        let before = backend
            .load_session_agents("host-1")
            .await
            .expect("initial agent catalog");
        assert!(!before.is_empty());
        access.host.lock().unwrap().host_online = false;
        let offline = backend
            .load_session_agents("host-1")
            .await
            .expect("offline Host falls back to the cached catalog");
        assert_eq!(
            offline.len(),
            before.len(),
            "offline fallback keeps the last verified catalog"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pairing_prompt_and_decision_cross_the_live_backend() {
        use crate::api::test_support::FakeAccess;
        use crate::api::PairingDecision;

        let access = FakeAccess::start().await;
        let invitation = access.pairing_uri();
        let fingerprint = access.fingerprint();
        let (_dir, backend, _key) = fixture();
        let shell_reader = backend.clone();
        let (prompts, mut prompt) = mpsc::unbounded_channel();
        let (decisions, decision) = mpsc::unbounded_channel();
        let attempt = tokio::spawn(async move {
            backend
                .pair_standalone(&invitation, prompts, decision)
                .await
        });
        let reached = prompt.recv().await.expect("prompt");
        assert_eq!(reached.fingerprint, fingerprint);
        assert!(!reached.fingerprint_display.is_empty());
        decisions
            .send(PairingDecision::expect(fingerprint))
            .expect("decision");
        let outcome = attempt.await.expect("attempt").expect("outcome");
        assert_eq!(outcome.host_id, reached.host_id);
        // The paired Host is now visible through the same backend.
        let shell = shell_reader.load_shell().await.expect("shell");
        assert_eq!(shell.hosts.len(), 1);
        assert_eq!(shell.hosts[0].host_id, reached.host_id);
    }

    // The whole point of the dedupe: one shell load owns exactly one
    // `/v1/hosts` read because the device-access probe's directory is persisted
    // instead of being read again by `Core::hosts`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_live_shell_load_reads_the_host_directory_once() {
        let (_dir, backend, _key, access) = paired_backend().await;
        let before = access.host.lock().unwrap().hosts_queries;
        let shell = backend
            .load_shell_with(ShellLoadOptions::default())
            .await
            .expect("authoritative shell");
        assert_eq!(shell.hosts.len(), 1);
        assert_eq!(shell.hosts[0].host_id, "host-1");
        assert_eq!(
            access.host.lock().unwrap().hosts_queries - before,
            1,
            "the probe result is persisted through the single writer, not re-read"
        );

        // The persisted directory now feeds the cache-first projection with no
        // additional network call.
        let before = access.host.lock().unwrap().hosts_queries;
        let cached = backend
            .cached_hosts()
            .await
            .expect("cached hosts")
            .expect("a paired backend owns a host cache");
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].host_id, "host-1");
        assert_eq!(
            access.host.lock().unwrap().hosts_queries,
            before,
            "cached_hosts never reads Access"
        );
    }

    // The deduplicated cold-start options probe once too: the `/v1/hosts`
    // duplicate is removed regardless of account-verification policy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cache_first_shell_load_probes_once_and_never_reads_twice() {
        let (_dir, backend, _key, access) = paired_backend().await;
        let before = access.host.lock().unwrap().hosts_queries;
        let shell = backend
            .load_shell_with(ShellLoadOptions::cache_first())
            .await
            .expect("cache-first shell");
        assert_eq!(shell.hosts.len(), 1);
        assert_eq!(
            access.host.lock().unwrap().hosts_queries - before,
            1,
            "one probe, no follow-up directory read"
        );
    }

    // A purely local shell load projects the last cached directory and makes no
    // network call at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_local_only_shell_load_projects_the_cached_directory() {
        let (_dir, backend, _key, access) = paired_backend().await;
        backend
            .load_shell()
            .await
            .expect("seed the directory cache");
        let before = access.host.lock().unwrap().hosts_queries;
        let shell = backend
            .load_shell_with(ShellLoadOptions::local_only())
            .await
            .expect("local shell");
        assert_eq!(shell.hosts.len(), 1);
        assert_eq!(
            access.host.lock().unwrap().hosts_queries,
            before,
            "a local-only load performs no directory read"
        );
    }

    // `NetworkRestored`-style recovery clears only the named Host's backoff.
    #[tokio::test]
    async fn the_live_backend_resets_one_hosts_reconnect_backoff() {
        let (_dir, backend, _key) = fixture();
        let core = backend.core();
        let _ = core.runtime().next_reconnect_delay("host-1");
        let _ = core.runtime().next_reconnect_delay("host-1");
        assert_eq!(core.runtime().reconnect_count("host-1"), 2);
        backend
            .reset_reconnect("host-1")
            .await
            .expect("reset reconnect");
        assert_eq!(core.runtime().reconnect_count("host-1"), 0);
        assert_eq!(
            core.runtime().reconnect_count("host-2"),
            0,
            "another Host's counter is untouched"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transient_host_directory_failure_preserves_last_shell_projection() {
        use crate::api::test_support::FakeAccess;
        use crate::api::PairingDecision;
        use crate::app_state::{AppAction, AppController, StoreScope, StoreSnapshot};

        let access = FakeAccess::start().await;
        let invitation = access.pairing_uri();
        let fingerprint = access.fingerprint();
        let (_dir, backend, _key) = fixture();
        let (prompts, mut prompt) = mpsc::unbounded_channel();
        let (decisions, decision) = mpsc::unbounded_channel();
        let pairing_backend = backend.clone();
        let attempt = tokio::spawn(async move {
            pairing_backend
                .pair_standalone(&invitation, prompts, decision)
                .await
        });
        let _reached = prompt.recv().await.expect("prompt");
        decisions
            .send(PairingDecision::expect(fingerprint))
            .expect("decision");
        let outcome = attempt.await.expect("attempt").expect("outcome");

        let controller = AppController::new(Arc::new(backend));
        controller
            .dispatch(AppAction::RefreshShell)
            .await
            .expect("initial shell refresh");
        let StoreSnapshot::Shell(before) = controller.snapshot(StoreScope::Shell) else {
            panic!("expected shell snapshot");
        };
        assert_eq!(before.hosts.len(), 1);
        assert_eq!(before.hosts[0].host_id, outcome.host_id);
        assert_eq!(
            before.active_host.as_deref(),
            Some(outcome.host_id.as_str())
        );

        // Drop FakeAccess to simulate a transient Host-directory read failure.
        drop(access);
        let refresh_error = controller
            .dispatch(AppAction::RefreshShell)
            .await
            .expect_err("transient directory outage must surface an error");
        let StoreSnapshot::Shell(after) = controller.snapshot(StoreScope::Shell) else {
            panic!("expected shell snapshot");
        };
        assert_eq!(after.error, Some(refresh_error));
        assert!(!after.loading);
        assert_eq!(after.hosts.len(), 1);
        assert_eq!(after.hosts[0].host_id, outcome.host_id);
        assert_eq!(after.active_host.as_deref(), Some(outcome.host_id.as_str()));
    }

    #[tokio::test]
    async fn an_unpaired_core_reports_every_operation_without_a_network_round_trip() {
        let (dir, backend, key) = fixture();
        let shell = backend.load_shell().await.expect("shell");
        assert!(!shell.paired);
        assert!(!shell.signed_in);
        assert!(shell.hosts.is_empty());
        assert_eq!(backend.service(), ClientService::Standalone);

        assert!(backend.connect_host("host-1").await.is_err());
        backend.disconnect_host("host-1");
        assert!(backend
            .load_session_page(&SessionListRequest::first_page("host-1"))
            .await
            .is_err());
        assert!(backend.load_session_capabilities(&key).await.is_err());
        assert!(backend.load_model_catalog(&key).await.is_err());
        assert!(backend.read_session_model(&key).await.is_err());
        let sample_model = crate::api::SessionModel {
            pending: None,
            last_used: None,
            default_selection: None,
            default_is_fallback: false,
            next: Some(crate::api::ModelChoice {
                provider: "openai".into(),
                model: "gpt-5".into(),
                effort: Some("high".into()),
            }),
            pending_known: true,
        };
        assert!(backend.cached_session_model("host-1", "s1").await.is_err());
        assert!(backend
            .save_session_model("host-1", "s1", &sample_model)
            .await
            .is_err());
        assert_eq!(backend.cached_session_model("", "s1").await.unwrap(), None);
        backend
            .save_session_model("", "s1", &sample_model)
            .await
            .unwrap();
        assert!(backend
            .select_session_model(&key, "openai", "gpt", Some("high"))
            .await
            .is_err());
        assert!(backend
            .create_session("host-1", CreateSessionInput::default(), None)
            .await
            .is_err());
        assert!(backend.fork_session(&key).await.is_err());
        assert!(backend.load_history(&key, None).await.is_err());
        assert!(backend
            .send_message(&key, "hello", DeliveryMode::EnqueueAfterRun)
            .await
            .is_err());
        assert!(backend.load_queue(&key).await.is_err());
        assert!(backend
            .mutate_queue(&key, "item-1", PendingQueueAction::Remove, "")
            .await
            .is_err());
        assert!(backend.interrupt(&key).await.is_err());
        assert!(backend
            .resolve_approval("host-1", "approval-1", true, &[0; 32], 1)
            .await
            .is_err());
        let batch = QuestionBatchInfo {
            session_id: key.session_id.clone(),
            batch_id: "batch-1".to_owned(),
            source_epoch: "epoch".to_owned(),
            version: 1,
            digest: vec![0; 32],
            phase: "QUESTION_OPEN".to_owned(),
            questions: Vec::new(),
            answerable: true,
            content_unavailable: false,
        };
        assert!(backend
            .answer_questions(&key, &batch, Vec::<QuestionAnswer>::new())
            .await
            .is_err());
        assert!(backend.load_session_details(&key).await.is_err());
        assert!(backend.load_session_agents("host-1").await.is_err());
        assert!(backend.load_session_create_agents("host-1").await.is_err());
        assert!(backend.session_create_supported("host-1").await.is_err());
        assert!(backend
            .load_host_model_catalog("host-1", Some("ios"))
            .await
            .is_err());
        assert!(backend.load_session_model_catalog(&key).await.is_err());
        let _ = backend.load_cached_history(&key).await;
        assert!(backend.recover_send(&key, "operation-1").await.is_err());
        assert!(backend
            .recover_retained_send("operation-1", false)
            .await
            .is_err());
        let reference = crate::history::MessageReference::new(
            key.clone(),
            "message-1",
            "source-locator-1",
            "content-v2",
        )
        .expect("message reference");
        assert!(backend.read_history_message(&reference).await.is_err());
        let _ = backend.load_cached_message_count(&key).await;
        assert!(backend
            .send_message_with_operation_id(
                "operation-2",
                &key,
                "hello",
                DeliveryMode::EnqueueAfterRun,
            )
            .await
            .is_err());
        assert!(backend.wait_for_quiescence(&key, 10).await.is_err());
        assert!(backend.cancel_question(&key, &batch).await.is_err());
        assert!(backend.refresh_questions(&key).await.is_err());
        assert!(backend.refresh_approvals(&key).await.is_err());
        let _ = backend.load_draft(&key).await;
        let _ = backend.save_draft(&key, "draft").await;
        let _ = backend.clear_draft(&key).await;
        let _ = backend.select_default_host("host-1").await;
        let _ = backend
            .set_last_session(LastSessionRef {
                host_id: "host-1".to_owned(),
                session_id: "session-1".to_owned(),
                title: "Synthetic session".to_owned(),
            })
            .await;
        let _ = backend.clear_last_session().await;
        let _ = backend.refresh_diagnostics().await;
        let _ = backend.clear_diagnostics().await;
        assert!(backend.describe_attachment(&key, "ref-1").await.is_err());
        assert!(backend.load_retained_operations().await.is_err());
        assert!(backend
            .recover_pending_command("operation-1")
            .await
            .is_err());
        assert!(backend.revoke_cloud_host("host-1").await.is_err());
        let _ = backend.revoke_device().await;
        backend.stop_host_monitor().await.expect("stop monitor");
        backend
            .forget_local_device()
            .await
            .expect("an unpaired profile has no remote grant to revoke");
        assert!(backend
            .observe(&key, ObservationInterests::both())
            .await
            .is_err());
        assert!(backend.cloud_auth_start().await.is_err());
        assert!(backend
            .cloud_auth_start_android("production")
            .await
            .is_err());
        assert!(backend.cloud_auth_recover().await.is_err());
        assert!(backend
            .cloud_auth_complete("whalerein://auth/callback")
            .await
            .is_err());
        assert!(backend.cloud_auth_cancel().await.is_err());
        assert!(backend.refresh_cloud_account().await.is_err());
        assert!(backend.cloud_sign_out().await.is_err());
        assert!(backend.cloud_account_sessions().await.is_err());
        assert!(backend.cloud_revoke_session("session-1").await.is_err());
        assert!(backend.cloud_revoke_all_sessions().await.is_err());
        assert!(backend.cloud_directory().await.is_err());
        assert!(backend.connect_cloud("host-1").await.is_err());

        let capture = backend.load_diagnostics().await.expect("diagnostics");
        assert!(!capture.capture_id.is_empty());
        let target = dir.path().join("report.json");
        let _ = backend
            .export_diagnostics(target.to_str().expect("path"))
            .await;

        let (progress, mut received) = mpsc::unbounded_channel();
        let request = AttachmentRequest {
            key: key.clone(),
            reference: "ref-1".to_owned(),
            destination: dir.path().to_string_lossy().into_owned(),
            file_name: Some("file.bin".to_owned()),
            overwrite: true,
        };
        assert!(backend
            .download_attachment(request, progress, Cancellation::new())
            .await
            .is_err());
        assert!(received.try_recv().is_err());
        assert_eq!(backend.core().service_label(), "Standalone");
        let advertised = live_backend(Arc::clone(backend.core()));
        assert!(!advertised.load_shell().await.expect("shell").paired);
    }

    #[test]
    fn cloud_records_project_api_values_without_credentials() {
        let account = cloud_account(crate::api::SignedInAccount {
            account: crate::api::AccountIdentity {
                id: "acct-1".to_owned(),
                email: "user@example.test".to_owned(),
                issuer: "https://login.example.test".to_owned(),
                subject: "subject-1".to_owned(),
            },
            workspace: crate::api::AccountWorkspace {
                id: "workspace-1".to_owned(),
            },
        });
        assert_eq!(account.account_id, "acct-1");
        assert_eq!(account.workspace_id, "workspace-1");

        let session = cloud_session(crate::api::AccountSessionInfo {
            session_id: "session-1".to_owned(),
            instance_id: "ios".to_owned(),
            expires_at: 42,
            state: crate::api::AccountSessionState::Active,
        });
        assert_eq!(session.state, "active");

        let host = cloud_directory_host(crate::api::AccountHost {
            host_id: "host-1".to_owned(),
            display_name: "Studio".to_owned(),
            agent_count: 2,
            connected_clients: 1,
            summary_observed_at_unix_ms: 7,
            summary_stale: false,
            enrolled: true,
            online: true,
            presence: "online".to_owned(),
            observation: "observed".to_owned(),
            enrollment_state: "enrolled".to_owned(),
            pairing_eligible: true,
            device_access: "granted".to_owned(),
            route: None,
        });
        assert_eq!(host.display_name, "Studio");
        assert_eq!(host.device_access, "granted");

        let attempt = cloud_attempt(crate::api::CloudAuthAttempt {
            url: "https://login.example.test/authorize".to_owned(),
            attempt_id: "attempt-1".to_owned(),
        });
        assert_eq!(attempt.attempt_id, "attempt-1");

        let connected = cloud_connect(crate::api::PairingOutcome {
            operation_id: Some("op-1".to_owned()),
            host_id: "host-1".to_owned(),
            device_id: "device-1".to_owned(),
            fingerprint: "ab".repeat(32),
            access_url: "https://host-1.access.example/secret".to_owned(),
            host_grant_id: Some("grant".to_owned()),
        });
        assert_eq!(connected.host_id, "host-1");
        let rendered = format!("{account:?} {session:?} {host:?} {attempt:?} {connected:?}");
        assert!(!rendered.contains("secret"));
        assert!(!rendered.contains("access_url"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reentering_the_same_host_keeps_its_healthy_connection() {
        let (_dir, backend, _key, _access) = paired_backend().await;
        let _first = backend
            .start_host_monitor(vec!["host-1".into()])
            .await
            .expect("start monitor");
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(connection) = backend.core().running_connection_for_test("host-1") {
                    break connection;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the monitor must open the Host connection");

        let _second = backend
            .start_host_monitor(vec!["host-1".into()])
            .await
            .expect("re-enter monitor");
        let second = backend
            .core()
            .running_connection_for_test("host-1")
            .expect("re-entering the same scope must keep the connection");
        assert!(
            Arc::ptr_eq(&first, &second),
            "a same-Host monitor re-entry must not tear down the healthy WebSocket"
        );
        backend.stop_host_monitor().await.expect("stop monitor");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_live_backend_host_monitor_registers_and_releases_hosts() {
        let (_dir, backend, _key) = fixture();
        // Empty and duplicate host ids are normalized; an unpaired Core still
        // owns a monitor task whose failure is reported through the stream.
        let subscription = backend
            .start_host_monitor(vec![
                "".to_owned(),
                "host-1".to_owned(),
                "host-1".to_owned(),
            ])
            .await
            .expect("start monitor");
        backend.stop_host_monitor().await.expect("stop monitor");
        drop(subscription);
        let empty = backend
            .start_host_monitor(Vec::new())
            .await
            .expect("empty monitor");
        assert!(empty.changes.is_empty());
        backend
            .stop_host_monitor()
            .await
            .expect("stop empty monitor");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_draft_documents_never_tear_text_from_attachment_metadata() {
        let (_dir, backend, key, _access) = paired_backend().await;
        let upload = |name: &str| crate::app_state::snapshot::AppDraftLocalUpload {
            id: format!("u-{name}"),
            name: name.to_owned(),
            media_type: "application/octet-stream".to_owned(),
            size_bytes: 4,
            kind: crate::app_state::snapshot::AppDraftLocalUploadKind::File,
            staging_path: format!("/tmp/{name}"),
            thumbnail_path: None,
            upload_state: crate::app_state::snapshot::AppDraftUploadState::Staged,
            error: None,
        };
        let doc_a = crate::app_state::backend::DraftDocument {
            text: "aaaa".to_owned(),
            remote_refs: Vec::new(),
            local_uploads: vec![upload("a.bin")],
        };
        let doc_b = crate::app_state::backend::DraftDocument {
            text: "bbbb".to_owned(),
            remote_refs: Vec::new(),
            local_uploads: vec![upload("b.bin")],
        };
        for iteration in 0..40 {
            let first = {
                let backend = backend.clone();
                let key = key.clone();
                let doc = doc_a.clone();
                tokio::spawn(async move { backend.save_draft_document(&key, &doc).await })
            };
            let second = {
                let backend = backend.clone();
                let key = key.clone();
                let doc = doc_b.clone();
                tokio::spawn(async move { backend.save_draft_document(&key, &doc).await })
            };
            first.await.expect("join a").expect("save a");
            second.await.expect("join b").expect("save b");
            let loaded = backend
                .load_draft_document(&key)
                .await
                .expect("load")
                .expect("document persisted");
            let names: Vec<&str> = loaded
                .local_uploads
                .iter()
                .map(|upload| upload.name.as_str())
                .collect();
            let coherent = match loaded.text.as_str() {
                "aaaa" => names == ["a.bin"],
                "bbbb" => names == ["b.bin"],
                other => panic!("iteration {iteration}: unexpected text {other:?}"),
            };
            assert!(
                coherent,
                "iteration {iteration}: persisted text {:?} and attachment metadata {:?} came from different documents",
                loaded.text, names
            );
        }
    }
}

#[cfg(test)]
mod observe_replacement_tests {
    use super::*;
    use crate::api::test_support::FakeAccess;
    use crate::api::{
        CoreOptions, MemorySecretStore, ObservationInterests, PairingDecision, SessionKey,
    };
    use prost::Message as _;
    use std::sync::Arc;
    use std::time::Duration;
    use whalerein_proto::{
        session_update, EventEnvelope, EventPayload, SessionKey as WireSessionKey, SessionUpdate,
    };

    async fn setup() -> (tempfile::TempDir, LiveCoreBackend, SessionKey, FakeAccess) {
        let access = FakeAccess::start().await;
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(CoreOptions {
            data_dir: dir.path().to_path_buf(),
            secrets: Arc::new(MemorySecretStore::new()),
        })
        .unwrap();
        core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        core.sessions("host-1").await.unwrap();
        let key = SessionKey::new("host-1", "session-1").unwrap();
        core.sync_session(&key).await.unwrap();
        let backend = LiveCoreBackend::new(Arc::new(core));
        (dir, backend, key, access)
    }

    async fn seal(core: &Core, update: SessionUpdate) -> EventEnvelope {
        // A reconnect/rotation during setup can briefly clear the runtime
        // channel. Wait (bounded) for the current channel instead of racing it;
        // the events must be sealed under whichever channel is current.
        let channel = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(channel) = core.runtime.channel("host-1") {
                    return channel;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("runtime channel must be available for event sealing");
        let aad = crate::security::EventAad {
            host_id: channel.host_id(),
            device_id: channel.device_id(),
            channel_id: channel.channel_id(),
            created_at_unix_ms: 1,
        };
        let bytes = EventPayload {
            watch_closed: None,
            update: Some(update),
            catalog_changed: None,
        }
        .encode_to_vec();
        let frame = channel.seal_event(&aad, &bytes).unwrap();
        EventEnvelope {
            host_id: channel.host_id().into(),
            device_id: channel.device_id().into(),
            channel_id: channel.channel_id().into(),
            created_at_unix_ms: 1,
            nonce: frame.nonce,
            ciphertext: frame.ciphertext,
            relay_version: 6,
            ..Default::default()
        }
    }

    async fn state_event(core: &Core, revision: u64) -> EventEnvelope {
        seal(
            core,
            SessionUpdate {
                watch_id: "watch-1".into(),
                session: Some(WireSessionKey {
                    host_id: "host-1".into(),
                    session_id: "session-1".into(),
                }),
                payload: Some(session_update::Payload::State(
                    whalerein_proto::SessionState {
                        session: Some(WireSessionKey {
                            host_id: "host-1".into(),
                            session_id: "session-1".into(),
                        }),
                        live_epoch: "epoch".into(),
                        revision,
                        history_head: "bookmark:committed".into(),
                        run_phase: whalerein_proto::RunPhase::Idle as i32,
                        questions: None,
                        projection_id: "projection-1".into(),
                    },
                )),
            },
        )
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn second_observe_replaces_an_undrained_subscription() {
        let (_dir, backend, key, access) = setup().await;
        let core = backend.core().clone();
        let first = tokio::time::timeout(
            Duration::from_secs(5),
            backend.observe(&key, ObservationInterests::both()),
        )
        .await
        .expect("first observe timed out")
        .expect("first observe");
        // Wait deterministically for the observation to attach. The fake
        // Access WebSocket may already be connected from setup, so connection
        // readiness alone is not enough: wait until the observation has emitted
        // its attach baseline without reading from the undrained receiver.
        access.ws.wait_ready().await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while first.events.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("observation baseline must arrive before live events are published");
        let mut seq = 0u64;
        for _ in 0..1200 {
            if first.events.len() >= 256 {
                break;
            }
            seq += 1;
            access
                .ws
                .publish_event(&state_event(&core, 10_000 + seq).await);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // Fill the old subscription's 256-event buffer without reading from it.
        for _ in 0..250 {
            if first.events.len() >= 256 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            first.events.len(),
            256,
            "the first subscription buffer must be full before replacement"
        );
        // Keep producing events after the buffer is full so the forwarding
        // task is parked in `sender.send` when the replacement begins.
        for _ in 0..30 {
            seq += 1;
            access
                .ws
                .publish_event(&state_event(&core, 10_000 + seq).await);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;

        // The old receiver is still alive and undrained. Replacing the
        // observation must not wait for the blocked forwarding send.
        let replacement = tokio::time::timeout(
            Duration::from_secs(2),
            backend.observe(&key, ObservationInterests::both()),
        )
        .await
        .expect("a second observe hung on the undrained previous subscription")
        .expect("second observe");
        drop(replacement);
        drop(first);
    }
}
