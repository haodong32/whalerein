//! In-memory CoreBackend implementation for deterministic scenarios.

use super::catalog::*;
use super::*;
use crate::app_state::backend::CachedAttachment;

pub struct ScenarioBackend {
    scenario: Scenario,
    senders: Mutex<HashMap<String, mpsc::Sender<SessionEvent>>>,
    counter: Mutex<u64>,
    behavior: ScenarioBehavior,
    self_ref: Mutex<Weak<ScenarioBackend>>,
    history_counter: Mutex<u32>,
    echo_counter: Mutex<u32>,
    approval_attempts: Mutex<u32>,
    recover_reads: Mutex<u32>,
    uncertain_command: Mutex<Option<(String, String, std::time::Instant)>>,
    watch_ended_pending: std::sync::atomic::AtomicBool,
    drafts: Mutex<HashMap<String, String>>,
    /// Remembered create-sheet choice per Host, mirroring the live cache row.
    create_preferences: Mutex<HashMap<String, (String, String)>>,
    default_host: Mutex<Option<String>>,
    removed_hosts: Mutex<Vec<String>>,
    identity_reset: std::sync::atomic::AtomicBool,
    diagnostics_cleared: std::sync::atomic::AtomicBool,
    /// Number of Host-level (not session) model-catalog reads the controller
    /// issued. Used by tests to tell a real Host catalog projection from a
    /// silently ignored action.
    host_catalog_reads: std::sync::atomic::AtomicUsize,
    /// Child sessions minted by create/fork, so a follow-up details read
    /// resolves the identity the Host confirmed.
    created_sessions: Mutex<HashMap<String, SessionSummary>>,
    /// Pending-operation status after an explicit recovery, keyed by id.
    recovered_operations: Mutex<HashMap<String, String>>,
    /// Remote push registration projection scripted by the last action.
    push: Mutex<PushSnapshot>,
    /// Number of registration sync attempts the controller issued.
    push_sync_attempts: std::sync::atomic::AtomicUsize,
    /// Number of cleanup requests the controller issued.
    push_cleanups: std::sync::atomic::AtomicUsize,
    /// Scripted attachment cache directory, so attachment-policy tests exercise
    /// the same persistence hooks as the live backend.
    attachment_cache_dir: Mutex<Option<std::path::PathBuf>>,
    /// Scripted persistent attachment rows.
    cached_attachments: Mutex<Vec<crate::app_state::backend::CachedAttachment>>,
    /// Number of identity resets that swept the scripted attachment cache.
    attachment_cache_clears: std::sync::atomic::AtomicUsize,
}

/// Optional scripted behavior layered on the deterministic scenario data.
#[derive(Debug, Clone, Default)]
pub struct ScenarioBehavior {
    /// Echo the committed user message back from the Host.
    pub echo_user: bool,
    /// Committed assistant reply delivered after a send.
    pub reply_text: Option<String>,
    /// Streamed preview text delivered before the reply.
    pub stream_text: Option<String>,
    /// Report the send as uncertain instead of settled.
    pub send_uncertain: bool,
    /// Report the send as rejected.
    pub send_rejected: bool,
    /// The Host reports this device as revoked while accepting a send.
    pub send_revoked: bool,
    /// Refuse the send with a workspace quota block.
    pub send_quota_blocked: bool,
    /// Retry hint carried by the scripted quota block, in milliseconds.
    pub quota_retry_after_ms: Option<u32>,
    /// Serve one short history page, fail the first older read, then continue
    /// one message per page.
    pub short_history: bool,
    /// Serve the long transcript in 50-message pages from the newest end.
    pub paged_history: bool,
    /// Reject the first approval decision as stale, then accept the retry.
    pub approval_changed_once: bool,
    /// After an approval conflict, the bounded approval refresh reports the
    /// approval is gone (resolved or expired elsewhere).
    pub approval_conflict_empty: bool,
    /// Override the approval decision command receipt status.
    pub approval_command: Option<crate::api::OnlineStatus>,
    /// Override the question answer command receipt status.
    pub question_command: Option<crate::api::OnlineStatus>,
    /// Override the pending queue mutation command receipt status.
    pub queue_command: Option<crate::api::OnlineStatus>,
    /// Override the session model selection command receipt status.
    pub model_selection_command: Option<crate::api::OnlineStatus>,
    /// Override the interrupt command receipt status.
    pub interrupt_command: Option<crate::api::OnlineStatus>,
    /// Keep an answered question batch observable briefly before removal.
    pub delay_question_removal: bool,
    /// Stream one assistant reply as soon as the conversation opens.
    pub stream_on_open: bool,
    /// Close the observation shortly after it opens.
    pub watch_ended_on_open: bool,
    /// Push a short Running phase after a send, then return to Idle.
    pub run_after_send: bool,
    /// Serve the scenario transcript from the local cache read.
    pub cached_history: bool,
    /// Leave the online history read pending forever.
    pub history_pending: bool,
    /// Fail the first recovered reply-content read, then succeed.
    pub recover_read_fails_once: bool,
    /// Initial composer draft for the scenario's active session.
    pub draft_text: Option<String>,
    /// Connection state reported by the probe and the seeded shell.
    pub host_connection_state: Option<String>,
    /// Terminal connection code reported alongside the state.
    pub host_connection_code: Option<String>,
    /// Fail every Cloud backend call, exercising the controller's error
    /// scoping without a network.
    pub cloud_failure: bool,
    /// Report a revoked account session from the Cloud refresh.
    pub cloud_unauthorized: bool,
    /// The Cloud directory reports this device as revoked.
    pub cloud_directory_revoked: bool,
    /// The Host reports this device as revoked while listing sessions.
    pub session_list_revoked: bool,
    /// The Host reports this device as revoked while observing history.
    pub session_history_revoked: bool,
    /// The Host reports this device as revoked while reading session details.
    pub session_details_revoked: bool,
    /// The Host reports this device as revoked while loading a draft.
    pub draft_revoked: bool,
    /// Lose the native callback-exchange response without a definitive result.
    pub cloud_auth_complete_timeout: bool,
    /// The Host reports this device as revoked while cancelling Cloud sign-in.
    pub cloud_auth_cancel_revoked: bool,
    /// The Host reports this device as revoked while creating a session.
    pub create_revoked: bool,
    /// The Host reports this device as revoked while selecting a default host.
    pub default_host_revoked: bool,
    /// The Host reports this device as revoked while revoking the device.
    pub revoke_device_revoked: bool,
    /// The Host reports this device as revoked while loading the shell.
    pub shell_revoked: bool,
    /// The Host reports an incompatible protocol version while loading the shell.
    pub shell_protocol_incompatible: bool,
    /// Authoritative shell load reports this device-grant state (defaults from
    /// the scenario). Exercises the "paired but not granted" recovery hole.
    pub shell_device_access: Option<String>,
    /// The Host reports this device as revoked while loading diagnostics.
    pub diagnostics_revoked: bool,
    /// The Host reports this device as revoked while starting the host monitor.
    pub host_monitor_revoked: bool,
    /// Fail the Standalone pairing attempt before any prompt is published.
    pub pairing_fails: bool,
    /// The Host reports this device as revoked while pairing.
    pub pairing_revoked: bool,
    /// Fail the local device-forget operation.
    pub forget_device_failure: bool,
    /// Never publish a pairing prompt, exercising the prompt window.
    pub pairing_silent: bool,
    /// Artificial delay between the approved pairing decision and its
    /// committed outcome, exercising the completion window after a decision.
    pub pairing_commit_delay_ms: u64,
    /// Confirmed prompt for a pairing attempt. Defaults to the scenario Host.
    pub pairing_prompt: Option<crate::api::PairingPrompt>,
}

impl ScenarioBackend {
    pub fn new(scenario: Scenario) -> Self {
        Self::new_with_behavior(scenario, ScenarioBehavior::default())
    }

    pub fn new_with_behavior(scenario: Scenario, behavior: ScenarioBehavior) -> Self {
        let mut drafts = HashMap::new();
        if let (Some(text), Some(session)) =
            (behavior.draft_text.clone(), scenario.active_session.clone())
        {
            if !text.is_empty() {
                drafts.insert(format!("{}/{}", scenario.host_id, session), text);
            }
        }
        let default_host = scenario.shell.default_host.clone();
        Self {
            scenario,
            senders: Mutex::new(HashMap::new()),
            counter: Mutex::new(0),
            behavior,
            self_ref: Mutex::new(Weak::new()),
            history_counter: Mutex::new(0),
            echo_counter: Mutex::new(0),
            approval_attempts: Mutex::new(0),
            recover_reads: Mutex::new(0),
            uncertain_command: Mutex::new(None),
            watch_ended_pending: std::sync::atomic::AtomicBool::new(true),
            drafts: Mutex::new(drafts),
            create_preferences: Mutex::new(HashMap::new()),
            default_host: Mutex::new(default_host),
            removed_hosts: Mutex::new(Vec::new()),
            identity_reset: std::sync::atomic::AtomicBool::new(false),
            diagnostics_cleared: std::sync::atomic::AtomicBool::new(false),
            host_catalog_reads: std::sync::atomic::AtomicUsize::new(0),
            created_sessions: Mutex::new(HashMap::new()),
            recovered_operations: Mutex::new(HashMap::new()),
            push: Mutex::new(PushSnapshot::default()),
            push_sync_attempts: std::sync::atomic::AtomicUsize::new(0),
            push_cleanups: std::sync::atomic::AtomicUsize::new(0),
            attachment_cache_dir: Mutex::new(None),
            cached_attachments: Mutex::new(Vec::new()),
            attachment_cache_clears: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Give this scenario a scripted attachment cache directory.
    pub fn with_attachment_cache_dir(self, dir: std::path::PathBuf) -> Self {
        *self.attachment_cache_dir.lock().expect("cache dir") = Some(dir);
        self
    }

    /// Scripted persistent attachment rows, for assertions about persistence.
    pub fn cached_attachment_rows(&self) -> Vec<crate::app_state::backend::CachedAttachment> {
        self.cached_attachments
            .lock()
            .expect("cached attachments")
            .clone()
    }

    /// Number of identity resets that swept the scripted cache.
    pub fn attachment_cache_clears(&self) -> usize {
        self.attachment_cache_clears
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn connection_state(&self) -> crate::api::ConnectionState {
        match self
            .behavior
            .host_connection_state
            .as_deref()
            .unwrap_or("connected")
        {
            "disconnected" => crate::api::ConnectionState::Disconnected,
            "connecting" => crate::api::ConnectionState::Connecting,
            "reconnecting" => crate::api::ConnectionState::Reconnecting,
            "offline" => crate::api::ConnectionState::Offline,
            "revoked" => crate::api::ConnectionState::Revoked,
            _ => crate::api::ConnectionState::Connected,
        }
    }

    fn connection_snapshot(&self, host_id: &str) -> ConnectionSnapshot {
        ConnectionSnapshot {
            host_id: host_id.to_owned(),
            state: self.connection_state(),
            code: self.behavior.host_connection_code.clone(),
            since_unix_ms: self.scenario.now_unix_ms.max(0) as u64,
        }
    }

    pub fn set_self(&self, weak: Weak<ScenarioBackend>) {
        *self.self_ref.lock().expect("scenario self") = weak;
    }

    pub fn scenario(&self) -> &Scenario {
        &self.scenario
    }

    /// Current remote push projection.
    pub fn push_snapshot(&self) -> PushSnapshot {
        self.push.lock().expect("push").clone()
    }

    /// Number of registration sync attempts the controller issued.
    pub fn push_sync_attempts(&self) -> usize {
        self.push_sync_attempts
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Number of push cleanup requests the controller issued.
    pub fn push_cleanups(&self) -> usize {
        self.push_cleanups.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Number of Host-level model-catalog reads issued through this backend.
    pub fn host_catalog_reads(&self) -> usize {
        self.host_catalog_reads
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn key_id(key: &SessionKey) -> String {
        format!("{}/{}", key.host_id, key.session_id)
    }

    fn next_id(&self) -> u64 {
        let mut counter = self.counter.lock().expect("scenario counter");
        *counter += 1;
        *counter
    }

    /// Push one live conversation update into an open observation.
    pub fn push_view_update(&self, key: &SessionKey, update: ViewUpdate) -> bool {
        let sender = {
            let senders = self.senders.lock().expect("scenario senders");
            senders.get(&Self::key_id(key)).cloned()
        };
        let Some(sender) = sender else {
            return false;
        };
        sender
            .try_send(event_payload(
                key,
                SessionEventPayload::Conversation(update),
            ))
            .is_ok()
    }

    /// Push one question facet update into an open observation.
    pub fn push_questions(&self, key: &SessionKey, view: QuestionView) -> bool {
        let sender = {
            let senders = self.senders.lock().expect("scenario senders");
            senders.get(&Self::key_id(key)).cloned()
        };
        let Some(sender) = sender else {
            return false;
        };
        sender
            .try_send(event_payload(key, SessionEventPayload::Questions(view)))
            .is_ok()
    }

    /// Resolve a session the scenario knows: seeded or minted by create/fork.
    fn known_session(&self, key: &SessionKey) -> Option<SessionSummary> {
        if key.host_id != self.scenario.host_id {
            return None;
        }
        let created = self
            .created_sessions
            .lock()
            .expect("created sessions")
            .get(&key.session_id)
            .cloned();
        created.or_else(|| {
            self.scenario
                .sessions
                .iter()
                .find(|session| session.session_id == key.session_id)
                .cloned()
        })
    }

    /// Distinct Agent rows derived from the scenario's session inventory.
    fn scenario_agents(&self) -> Vec<SourceInstance> {
        let mut agents: Vec<SourceInstance> = Vec::new();
        for session in &self.scenario.sessions {
            let agent_id = if session.instance_id.is_empty() {
                "agent-1"
            } else {
                session.instance_id.as_str()
            };
            if agents.iter().any(|agent| agent.agent_id == agent_id) {
                continue;
            }
            agents.push(SourceInstance {
                agent_id: agent_id.to_owned(),
                product: "dsh".to_owned(),
                name: "DSH".to_owned(),
                profile: "default".to_owned(),
                status: "online".to_owned(),
                conflict: false,
                sessions: self
                    .scenario
                    .sessions
                    .iter()
                    .filter(|session| {
                        (if session.instance_id.is_empty() {
                            "agent-1"
                        } else {
                            session.instance_id.as_str()
                        }) == agent_id
                    })
                    .count() as u64,
                clients: 1,
                last_seen_unix_ms: self.scenario.now_unix_ms,
                current_instance_id: None,
                availability: SourceAvailability::Online,
                capabilities: capabilities(self.scenario.running),
                checked: true,
                store_scope: "shared".to_owned(),
            });
        }
        agents
    }

    /// Descriptor for one attachment reference, from the seeded map or the
    /// committed transcript.
    fn attachment_descriptor(&self, reference: &str) -> Option<AttachmentDescriptor> {
        if let Some(descriptor) = self.scenario.attachment_descriptors.get(reference) {
            return Some(descriptor.clone());
        }
        self.scenario.history.iter().find_map(|message| {
            message.blocks.iter().find_map(|block| {
                let Some(crate::conversation::content_block::Content::Attachment(attachment)) =
                    block.content.as_ref()
                else {
                    return None;
                };
                (attachment.attachment_ref == reference).then(|| AttachmentDescriptor {
                    name: attachment.name.clone(),
                    media_type: attachment.media_type.clone(),
                    size: attachment.size,
                    available: attachment.available,
                })
            })
        })
    }

    fn handle(&self, status: OnlineStatus) -> CommandHandle {
        let id = self.next_id();
        CommandHandle {
            request_id: format!("request-{id}"),
            command_id: format!("command-{id}"),
            status,
            message_id: None,
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        }
    }
}

impl CoreBackend for ScenarioBackend {
    fn load_shell(&self) -> BoxFuture<'_, CoreResult<ShellStatus>> {
        if self.behavior.shell_revoked {
            return Box::pin(async { Err(CoreError::Revoked) });
        }
        if self.behavior.shell_protocol_incompatible {
            return Box::pin(async { Err(CoreError::ProtocolIncompatible) });
        }
        let mut status = self.scenario.shell.clone();
        if status.service.is_empty() {
            status.service = "standalone".to_owned();
        }
        if status.account_state.is_empty() {
            status.account_state = if status.signed_in {
                "signed_in"
            } else {
                "signed_out"
            }
            .to_owned();
        }
        if status.device_access.is_empty() {
            status.device_access = if status.paired { "ready" } else { "unpaired" }.to_owned();
        }
        if let Some(access) = &self.behavior.shell_device_access {
            status.device_access = access.clone();
        }
        let removed = self.removed_hosts.lock().expect("removed hosts").clone();
        status.hosts.retain(|host| !removed.contains(&host.host_id));
        if self
            .identity_reset
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            status.paired = false;
            status.signed_in = false;
            status.hosts.clear();
            status.recovery.clear();
            status.device_access = "unpaired".to_owned();
            status.account_state = "signed_out".to_owned();
        }
        status.default_host = self
            .default_host
            .lock()
            .expect("default host")
            .clone()
            .filter(|host| status.hosts.iter().any(|row| &row.host_id == host));
        status.connections = status
            .hosts
            .iter()
            .map(|host| self.connection_snapshot(&host.host_id))
            .collect();
        Box::pin(async move { Ok(status) })
    }

    fn start_host_monitor(
        &self,
        host_ids: Vec<String>,
    ) -> BoxFuture<'_, CoreResult<HostMonitorSubscription>> {
        if self.behavior.host_monitor_revoked {
            return Box::pin(async { Err(CoreError::Revoked) });
        }
        let (sender, changes) = mpsc::channel(16);
        let mut hosts = Vec::new();
        for host_id in host_ids {
            if !host_id.is_empty() && !hosts.contains(&host_id) {
                hosts.push(host_id);
            }
        }
        for host_id in hosts {
            let _ = sender.try_send(self.connection_snapshot(&host_id));
        }
        Box::pin(async move {
            Ok(HostMonitorSubscription {
                changes,
                catalog_changes: None,
            })
        })
    }

    fn stop_host_monitor(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn set_push_registration(
        &self,
        registration: PushRegistrationRequest,
    ) -> BoxFuture<'_, CoreResult<PushSnapshot>> {
        self.push_sync_attempts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut push = self.push.lock().expect("push");
        push.registration =
            registration
                .device_token
                .as_deref()
                .map(|token| PushRegistrationView {
                    platform: registration.platform,
                    bundle_id: registration.bundle_id.clone(),
                    environment: registration.environment,
                    has_device_token: !token.is_empty(),
                    has_push_to_start_token: registration
                        .push_to_start_token
                        .as_deref()
                        .is_some_and(|token| !token.is_empty()),
                    device_token_fingerprint: "scenario0".to_owned(),
                    preferences: registration.preferences,
                });
        push.sync_pending = false;
        push.last_error_code = None;
        push.registration_ready = push.registration.is_some();
        let status = push.clone();
        Box::pin(async move { Ok(status) })
    }

    fn clear_push_registration(&self) -> BoxFuture<'_, CoreResult<PushSnapshot>> {
        self.push_sync_attempts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self.push.lock().expect("push") = PushSnapshot::default();
        Box::pin(async { Ok(PushSnapshot::default()) })
    }

    fn set_live_activity_registration(
        &self,
        binding: LiveActivityRegistrationRequest,
    ) -> BoxFuture<'_, CoreResult<PushSnapshot>> {
        self.push_sync_attempts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut push = self.push.lock().expect("push");
        push.live_activity = binding
            .activity_token
            .as_deref()
            .map(|token| PushLiveActivityView {
                host_id: binding.session.host_id.clone(),
                route_key: binding.route_key.clone(),
                has_activity_token: !token.is_empty(),
                started_at_unix_ms: binding.started_at_unix_ms,
            });
        push.sync_pending = false;
        push.last_error_code = None;
        let status = push.clone();
        Box::pin(async move { Ok(status) })
    }

    fn retry_push_registration(&self) -> BoxFuture<'_, CoreResult<PushSnapshot>> {
        self.push_sync_attempts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut push = self.push.lock().expect("push");
        push.sync_pending = false;
        let status = push.clone();
        Box::pin(async move { Ok(status) })
    }

    fn cleanup_push_registration(&self) -> BoxFuture<'_, CoreResult<()>> {
        self.push_cleanups
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self.push.lock().expect("push") = PushSnapshot::default();
        Box::pin(async { Ok(()) })
    }

    fn load_draft(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<Option<String>>> {
        if self.behavior.draft_revoked {
            return Box::pin(async { Err(CoreError::Revoked) });
        }
        let key = Self::key_id(key);
        let value = self.drafts.lock().expect("drafts").get(&key).cloned();
        Box::pin(async move { Ok(value) })
    }

    fn save_draft(&self, key: &SessionKey, text: &str) -> BoxFuture<'_, CoreResult<()>> {
        let key = Self::key_id(key);
        let mut drafts = self.drafts.lock().expect("drafts");
        if text.is_empty() {
            drafts.remove(&key);
        } else {
            drafts.insert(key, text.to_owned());
        }
        Box::pin(async { Ok(()) })
    }

    fn clear_draft(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<()>> {
        let key = Self::key_id(key);
        self.drafts.lock().expect("drafts").remove(&key);
        Box::pin(async { Ok(()) })
    }

    fn create_preference(
        &self,
        host_id: &str,
    ) -> BoxFuture<'_, CoreResult<Option<(String, String)>>> {
        let value = self
            .create_preferences
            .lock()
            .expect("create preferences")
            .get(host_id)
            .cloned();
        Box::pin(async move { Ok(value) })
    }

    fn save_create_preference(
        &self,
        host_id: &str,
        agent_id: &str,
        cwd: &str,
    ) -> BoxFuture<'_, CoreResult<()>> {
        self.create_preferences
            .lock()
            .expect("create preferences")
            .insert(host_id.to_owned(), (agent_id.to_owned(), cwd.to_owned()));
        Box::pin(async { Ok(()) })
    }

    fn forget_device(&self) -> BoxFuture<'_, CoreResult<()>> {
        if self.behavior.forget_device_failure {
            return Box::pin(async { Err(CoreError::Conflict("forget failed".into())) });
        }
        self.identity_reset
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.drafts.lock().expect("drafts").clear();
        self.create_preferences
            .lock()
            .expect("create preferences")
            .clear();
        *self.default_host.lock().expect("default host") = None;
        Box::pin(async { Ok(()) })
    }

    fn forget_local_device(&self) -> BoxFuture<'_, CoreResult<()>> {
        self.identity_reset
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.drafts.lock().expect("drafts").clear();
        self.create_preferences
            .lock()
            .expect("create preferences")
            .clear();
        *self.default_host.lock().expect("default host") = None;
        Box::pin(async { Ok(()) })
    }

    fn revoke_device(&self) -> BoxFuture<'_, CoreResult<()>> {
        if self.behavior.revoke_device_revoked {
            return Box::pin(async { Err(CoreError::Revoked) });
        }
        self.identity_reset
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.create_preferences
            .lock()
            .expect("create preferences")
            .clear();
        *self.default_host.lock().expect("default host") = None;
        Box::pin(async { Ok(()) })
    }

    fn cloud_auth_start(&self) -> BoxFuture<'_, CoreResult<CloudAuthAttemptInfo>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        let attempt = CloudAuthAttemptInfo {
            url: "https://login.whalerein.test/authorize?state=scenario".to_owned(),
            attempt_id: "0123456789abcdef0123456789abcdef".to_owned(),
        };
        Box::pin(async move { Ok(attempt) })
    }

    fn cloud_environment(&self) -> Option<String> {
        // Scenarios model one opened Cloud instance, so the payload-free
        // sign-in action resolves an environment exactly like the live path.
        Some("production".to_owned())
    }

    fn cloud_auth_start_android(
        &self,
        _environment: &str,
    ) -> BoxFuture<'_, CoreResult<CloudAuthAttemptInfo>> {
        self.cloud_auth_start()
    }

    fn cloud_auth_recover(&self) -> BoxFuture<'_, CoreResult<CloudAccountProfile>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        Box::pin(async move { Ok(scenario_cloud_account()) })
    }

    fn cloud_auth_complete(
        &self,
        _callback_url: &str,
    ) -> BoxFuture<'_, CoreResult<CloudAccountProfile>> {
        if self.behavior.cloud_auth_complete_timeout {
            return Box::pin(async { Err(CoreError::Timeout) });
        }
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        Box::pin(async move { Ok(scenario_cloud_account()) })
    }

    fn cloud_auth_cancel(&self) -> BoxFuture<'_, CoreResult<()>> {
        if self.behavior.cloud_auth_cancel_revoked {
            return Box::pin(async { Err(CoreError::Revoked) });
        }
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        Box::pin(async { Ok(()) })
    }

    fn refresh_cloud_account(&self) -> BoxFuture<'_, CoreResult<CloudAccountProfile>> {
        if self.behavior.cloud_failure || self.behavior.cloud_unauthorized {
            return Box::pin(async { Err(CoreError::Unauthorized) });
        }
        Box::pin(async move { Ok(scenario_cloud_account()) })
    }

    fn cloud_sign_out(&self) -> BoxFuture<'_, CoreResult<bool>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        Box::pin(async { Ok(false) })
    }

    fn cloud_account_sessions(&self) -> BoxFuture<'_, CoreResult<Vec<CloudAccountSessionInfo>>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        Box::pin(async {
            Ok(vec![
                CloudAccountSessionInfo {
                    session_id: "session-scenario".to_owned(),
                    instance_id: "ios".to_owned(),
                    expires_at: 1_800_000_000,
                    state: "active".to_owned(),
                },
                CloudAccountSessionInfo {
                    session_id: "session-other".to_owned(),
                    instance_id: "android".to_owned(),
                    expires_at: 1_800_000_600,
                    state: "active".to_owned(),
                },
            ])
        })
    }

    fn cloud_revoke_session(&self, session_id: &str) -> BoxFuture<'_, CoreResult<String>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        // Revoking the scenario's current session ends this installation's
        // Cloud sign-in, so its push projection is cleared like sign-out.
        if session_id == "session-scenario" {
            *self.push.lock().expect("push") = PushSnapshot::default();
        }
        Box::pin(async { Ok("revoked".to_owned()) })
    }

    fn cloud_revoke_all_sessions(&self) -> BoxFuture<'_, CoreResult<String>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        *self.push.lock().expect("push") = PushSnapshot::default();
        Box::pin(async { Ok("pending".to_owned()) })
    }

    fn cloud_directory(&self) -> BoxFuture<'_, CoreResult<Vec<CloudDirectoryHostEntry>>> {
        if self.behavior.cloud_directory_revoked {
            return Box::pin(async { Err(CoreError::Revoked) });
        }
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        Box::pin(async { Ok(scenario_cloud_directory()) })
    }

    fn connect_cloud(&self, host_id: &str) -> BoxFuture<'_, CoreResult<CloudConnectOutcome>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        let host_id = host_id.to_owned();
        Box::pin(async move {
            Ok(CloudConnectOutcome {
                operation_id: Some(format!("connect-{host_id}")),
                host_id,
                device_id: "device-scenario".to_owned(),
                fingerprint: "ab".repeat(32),
            })
        })
    }

    fn revoke_cloud_host(&self, host_id: &str) -> BoxFuture<'_, CoreResult<String>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        let host_id = host_id.to_owned();
        self.removed_hosts
            .lock()
            .expect("removed hosts")
            .push(host_id.clone());
        let mut default = self.default_host.lock().expect("default host");
        if default.as_deref() == Some(host_id.as_str()) {
            *default = None;
        }
        Box::pin(async move { Ok("revoked".to_owned()) })
    }

    /// Remove one Standalone Host from the deterministic shell.
    ///
    /// The scenario stays total: an unknown Host is `not_found`, removing the
    /// only Host marks the identity unpaired (the next load reports no Hosts),
    /// and the default Host is cleared when it was the target.
    fn remove_standalone_host(&self, host_id: &str) -> BoxFuture<'_, CoreResult<()>> {
        let exists = self
            .scenario
            .shell
            .hosts
            .iter()
            .any(|host| host.host_id == host_id);
        if !exists {
            return Box::pin(async { Err(CoreError::NotFound("standalone Host".into())) });
        }
        let host_id = host_id.to_owned();
        {
            let mut removed = self.removed_hosts.lock().expect("removed hosts");
            if !removed.contains(&host_id) {
                removed.push(host_id.clone());
            }
            self.create_preferences
                .lock()
                .expect("create preferences")
                .remove(&host_id);
            let mut default = self.default_host.lock().expect("default host");
            if default.as_deref() == Some(host_id.as_str()) {
                *default = None;
            }
        }
        let remaining = self
            .scenario
            .shell
            .hosts
            .iter()
            .filter(|host| host.host_id != host_id)
            .count();
        if remaining == 0 {
            self.identity_reset
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Box::pin(async { Ok(()) })
    }

    fn pair_standalone(
        &self,
        _invitation: &str,
        prompt: mpsc::UnboundedSender<crate::api::PairingPrompt>,
        mut decision: mpsc::UnboundedReceiver<crate::api::PairingDecision>,
    ) -> BoxFuture<'_, CoreResult<crate::api::PairingOutcome>> {
        let behavior = self.behavior.clone();
        let host_id = self.scenario.host_id.clone();
        let device_id = format!("device-{host_id}");
        Box::pin(async move {
            if behavior.pairing_revoked {
                return Err(CoreError::Revoked);
            }
            if behavior.pairing_fails {
                return Err(CoreError::Unavailable("pairing is unavailable".into()));
            }
            let prompt_value = behavior
                .pairing_prompt
                .clone()
                .unwrap_or_else(|| scenario_pairing_prompt(&host_id));
            if !behavior.pairing_silent {
                let _ = prompt.send(prompt_value.clone());
            }
            let decision = decision
                .recv()
                .await
                .unwrap_or_else(crate::api::PairingDecision::reject);
            if !decision.approve {
                return Err(CoreError::PairingCancelled);
            }
            if let Some(expected) = decision.expected_fingerprint {
                let expected = crate::util::normalize_fingerprint(&expected);
                if expected != prompt_value.fingerprint {
                    return Err(CoreError::FingerprintMismatch {
                        expected,
                        actual: prompt_value.fingerprint.clone(),
                    });
                }
            }
            if behavior.pairing_commit_delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(
                    behavior.pairing_commit_delay_ms,
                ))
                .await;
            }
            Ok(crate::api::PairingOutcome {
                operation_id: None,
                host_id: prompt_value.host_id,
                device_id,
                fingerprint: prompt_value.fingerprint,
                access_url: prompt_value.access_url,
                host_grant_id: None,
            })
        })
    }

    /// Deterministic preflight: parse the same grammar Core uses, report no
    /// bound-origin conflict because a scenario has no persisted profile.
    fn pairing_preflight(
        &self,
        uri: &str,
    ) -> BoxFuture<'_, CoreResult<crate::api::InvitationPreflight>> {
        if self.behavior.pairing_revoked {
            return Box::pin(async { Err(CoreError::Revoked) });
        }
        let result = crate::pairing::invitation_preflight(uri, None);
        Box::pin(async move { result })
    }

    fn select_default_host(&self, host_id: &str) -> BoxFuture<'_, CoreResult<()>> {
        if self.behavior.default_host_revoked {
            return Box::pin(async { Err(CoreError::Revoked) });
        }
        let exists = self
            .scenario
            .shell
            .hosts
            .iter()
            .any(|host| host.host_id == host_id)
            && !self
                .removed_hosts
                .lock()
                .expect("removed hosts")
                .iter()
                .any(|removed| removed == host_id);
        if !exists {
            return Box::pin(async { Err(CoreError::NotFound("Host is not authorized".into())) });
        }
        *self.default_host.lock().expect("default host") = Some(host_id.to_owned());
        Box::pin(async { Ok(()) })
    }

    fn clear_diagnostics(&self) -> BoxFuture<'_, CoreResult<()>> {
        self.diagnostics_cleared
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn connect_host(&self, host_id: &str) -> BoxFuture<'_, CoreResult<ConnectionSnapshot>> {
        let host_id = host_id.to_owned();
        Box::pin(async move {
            Ok(ConnectionSnapshot {
                host_id,
                state: crate::api::ConnectionState::Connected,
                code: None,
                since_unix_ms: 0,
            })
        })
    }

    fn disconnect_host(&self, _host_id: &str) {}

    fn load_session_page(
        &self,
        request: &SessionListRequest,
    ) -> BoxFuture<'_, CoreResult<SessionList>> {
        let request = request.clone();
        let sessions = self.scenario.sessions.clone();
        let revoked = self.behavior.session_list_revoked;
        Box::pin(async move {
            if revoked {
                return Err(CoreError::Revoked);
            }
            if request.host_id != self.scenario.host_id {
                return Err(CoreError::NotFound("host".into()));
            }
            let cwd = request
                .cwd
                .as_deref()
                .map(str::trim)
                .filter(|cwd| !cwd.is_empty());
            let instance = request
                .instance_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty());
            let mut matching: Vec<SessionSummary> = sessions
                .into_iter()
                .filter(|session| instance.is_none_or(|id| session.instance_id == id))
                .filter(|session| cwd.is_none_or(|cwd| session.cwd == cwd))
                .filter(|session| {
                    crate::api::matches_session_query(&session.title, &session.cwd, &request.query)
                })
                .collect();
            let archived_count = matching.iter().filter(|session| session.archived).count() as u32;
            let workspaces = crate::cache::workspace_summaries(&matching);
            if !request.include_archived {
                matching.retain(|session| !session.archived);
            }
            crate::cache::sort_sessions(&mut matching);
            Ok(SessionList {
                sessions: matching,
                source: "remote".to_owned(),
                complete: true,
                next_cursor: None,
                archived_count,
                workspaces,
            })
        })
    }

    fn cached_sessions(&self, host_id: &str) -> BoxFuture<'_, CoreResult<Vec<SessionSummary>>> {
        let host_id = host_id.to_owned();
        let sessions = self.scenario.sessions.clone();
        Box::pin(async move {
            if host_id != self.scenario.host_id {
                return Err(CoreError::NotFound("host".into()));
            }
            Ok(sessions)
        })
    }

    fn cached_session_capabilities(
        &self,
        key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Option<SessionCapabilities>>> {
        let value = self.scenario.capabilities.get(&key.session_id).cloned();
        Box::pin(async move { Ok(value) })
    }

    fn load_session_capabilities(
        &self,
        key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Option<SessionCapabilities>>> {
        let value = self.scenario.capabilities.get(&key.session_id).cloned();
        Box::pin(async move { Ok(value) })
    }

    fn remote_fs_capabilities(
        &self,
        _host_id: &str,
    ) -> BoxFuture<'_, CoreResult<RemoteFsCapabilities>> {
        let capabilities = self
            .scenario
            .remote_fs
            .as_ref()
            .map(|remote| remote.capabilities)
            .unwrap_or_default();
        Box::pin(async move { Ok(capabilities) })
    }

    fn list_directory(
        &self,
        _host_id: &str,
        path: &str,
        _include_hidden: bool,
        limit: u32,
        cursor: Option<&str>,
    ) -> BoxFuture<'_, CoreResult<DirectoryPage>> {
        let Some(remote) = self.scenario.remote_fs.clone() else {
            return Box::pin(async { Err(CoreError::Unsupported) });
        };
        if remote.offline {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        if remote.permission_denied.iter().any(|denied| denied == path) {
            return Box::pin(async { Err(CoreError::Unauthorized) });
        }
        let offset = match cursor.map(str::trim).filter(|raw| !raw.is_empty()) {
            None => 0usize,
            Some(raw) => match raw
                .strip_prefix("offset:")
                .and_then(|n| n.parse::<usize>().ok())
            {
                Some(n) => n,
                None => {
                    return Box::pin(async {
                        Err(CoreError::InvalidInput("invalid cursor".into()))
                    })
                }
            },
        };
        let page = remote.directories.get(path).cloned().map(|mut page| {
            if offset > 0 || (limit > 0 && page.entries.len() > limit as usize) {
                let total = page.entries.len();
                let limit_usize = limit as usize;
                let slice: Vec<_> = page
                    .entries
                    .into_iter()
                    .skip(offset)
                    .take(limit_usize)
                    .collect();
                let next_offset = offset.saturating_add(slice.len());
                page.entries = slice;
                page.next_cursor = (next_offset < total).then(|| format!("offset:{next_offset}"));
                page.truncated = page.truncated || next_offset < total;
            }
            page
        });
        let path = path.to_owned();
        Box::pin(async move {
            page.ok_or_else(|| CoreError::NotFound(format!("no seeded directory {path}")))
        })
    }

    fn search_workspace_files(
        &self,
        _host_id: &str,
        root_path: &str,
        query: &str,
        _limit: u32,
    ) -> BoxFuture<'_, CoreResult<WorkspaceSearchPage>> {
        let Some(remote) = self.scenario.remote_fs.clone() else {
            return Box::pin(async { Err(CoreError::Unsupported) });
        };
        if remote.offline {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        let mut page = remote.searches.get(query).cloned().unwrap_or_default();
        if page.canonical_root.is_empty() {
            page.canonical_root = root_path.to_owned();
        }
        Box::pin(async move { Ok(page) })
    }

    fn create_directory(
        &self,
        _host_id: &str,
        parent_path: &str,
        name: &str,
    ) -> BoxFuture<'_, CoreResult<String>> {
        let Some(remote) = self.scenario.remote_fs.as_ref() else {
            return Box::pin(async { Err(CoreError::Unsupported) });
        };
        if remote.offline {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        if remote
            .permission_denied
            .iter()
            .any(|denied| denied == parent_path)
        {
            return Box::pin(async { Err(CoreError::Unauthorized) });
        }
        let parent = parent_path.trim_end_matches('/');
        let created = if parent.is_empty() {
            format!("/{name}")
        } else {
            format!("{parent}/{name}")
        };
        Box::pin(async move { Ok(created) })
    }

    fn composer_commands(
        &self,
        _key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Vec<ComposerCommandInfo>>> {
        let commands = self.scenario.composer_commands.clone();
        Box::pin(async move { Ok(commands) })
    }

    fn load_model_catalog(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<ModelCatalog>> {
        let catalog = self.scenario.catalog.clone();
        Box::pin(async move { Ok(catalog) })
    }

    fn load_session_details(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<SessionSummary>> {
        if self.behavior.session_details_revoked {
            return Box::pin(async { Err(CoreError::Revoked) });
        }
        let session = self
            .known_session(key)
            .ok_or_else(|| CoreError::NotFound("session details are unavailable".into()));
        Box::pin(async move { session })
    }

    fn load_session_agents(&self, host_id: &str) -> BoxFuture<'_, CoreResult<Vec<SourceInstance>>> {
        let agents = if host_id == self.scenario.host_id {
            self.scenario_agents()
        } else {
            Vec::new()
        };
        Box::pin(async move { Ok(agents) })
    }

    fn load_session_create_agents(
        &self,
        host_id: &str,
    ) -> BoxFuture<'_, CoreResult<Vec<SourceInstance>>> {
        let agents = if host_id == self.scenario.host_id {
            self.scenario_agents()
        } else {
            Vec::new()
        };
        Box::pin(async move { Ok(agents) })
    }

    fn session_create_supported(&self, host_id: &str) -> BoxFuture<'_, CoreResult<bool>> {
        let supported = host_id == self.scenario.host_id;
        Box::pin(async move { Ok(supported) })
    }

    fn load_host_model_catalog(
        &self,
        _host_id: &str,
        _instance_id: Option<&str>,
    ) -> BoxFuture<'_, CoreResult<ModelCatalog>> {
        self.host_catalog_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let catalog = self.scenario.catalog.clone();
        Box::pin(async move { Ok(catalog) })
    }

    fn load_session_model_catalog(
        &self,
        _key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<ModelCatalog>> {
        let catalog = self.scenario.catalog.clone();
        Box::pin(async move { Ok(catalog) })
    }

    fn describe_attachment(
        &self,
        _key: &SessionKey,
        reference: &str,
    ) -> BoxFuture<'_, CoreResult<AttachmentDescriptor>> {
        let descriptor = self
            .attachment_descriptor(reference)
            .ok_or_else(|| CoreError::NotFound("attachment occurrence is unavailable".into()));
        Box::pin(async move { descriptor })
    }

    fn attachment_cache_dir(&self) -> Option<std::path::PathBuf> {
        self.attachment_cache_dir.lock().expect("cache dir").clone()
    }

    fn cached_attachments(&self) -> CoreResult<Vec<CachedAttachment>> {
        Ok(self
            .cached_attachments
            .lock()
            .expect("cached attachments")
            .clone())
    }

    fn record_cached_attachment(&self, record: &CachedAttachment) -> CoreResult<()> {
        let mut rows = self.cached_attachments.lock().expect("cached attachments");
        rows.retain(|row| row.session != record.session || row.cache_key != record.cache_key);
        rows.push(record.clone());
        Ok(())
    }

    fn touch_cached_attachment(&self, key: &SessionKey, cache_key: &str) -> CoreResult<()> {
        let mut rows = self.cached_attachments.lock().expect("cached attachments");
        if let Some(row) = rows
            .iter_mut()
            .find(|row| &row.session == key && row.cache_key == cache_key)
        {
            row.last_accessed_unix_ms = crate::util::now_unix_ms();
        }
        Ok(())
    }

    fn forget_cached_attachment(&self, key: &SessionKey, cache_key: &str) -> CoreResult<()> {
        self.cached_attachments
            .lock()
            .expect("cached attachments")
            .retain(|row| !(&row.session == key && row.cache_key == cache_key));
        Ok(())
    }

    fn clear_cached_attachments_for_hosts(&self, hosts: &[String]) -> CoreResult<()> {
        self.cached_attachments
            .lock()
            .expect("cached attachments")
            .retain(|row| !hosts.contains(&row.session.host_id));
        Ok(())
    }

    fn clear_cached_attachments(&self) -> CoreResult<()> {
        self.cached_attachments
            .lock()
            .expect("cached attachments")
            .clear();
        self.attachment_cache_clears
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn load_retained_operations(&self) -> BoxFuture<'_, CoreResult<RetainedOperations>> {
        let mut operations = self.scenario.retained_operations.clone();
        let recovered = self
            .recovered_operations
            .lock()
            .expect("recovered operations")
            .clone();
        for operation in operations
            .retained
            .iter_mut()
            .chain(operations.pending.iter_mut())
        {
            if let Some(status) = recovered.get(&operation.operation_id) {
                operation.status = status.clone();
            }
        }
        Box::pin(async move { Ok(operations) })
    }

    fn recover_pending_command(
        &self,
        operation_id: &str,
    ) -> BoxFuture<'_, CoreResult<RetainedOperation>> {
        let pending = self
            .scenario
            .retained_operations
            .pending
            .iter()
            .find(|operation| operation.operation_id == operation_id)
            .cloned();
        let Some(mut operation) = pending else {
            return Box::pin(async {
                Err(CoreError::NotFound(
                    "operation is not retained for recovery".into(),
                ))
            });
        };
        operation.status = "confirmed".to_owned();
        if operation.kind == "control" {
            operation.receipt = Some(self.handle(OnlineStatus::Succeeded));
        }
        self.recovered_operations
            .lock()
            .expect("recovered operations")
            .insert(operation_id.to_owned(), operation.status.clone());
        Box::pin(async move { Ok(operation) })
    }

    fn read_session_model(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<SessionModel>> {
        let model = self.scenario.session_model.clone();
        Box::pin(async move { Ok(model) })
    }

    fn select_session_model(
        &self,
        _key: &SessionKey,
        provider: &str,
        model: &str,
        effort: Option<&str>,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let selected = ModelChoice {
            provider: provider.to_owned(),
            model: model.to_owned(),
            effort: effort.map(str::to_owned),
        };
        let status = self
            .behavior
            .model_selection_command
            .unwrap_or(OnlineStatus::Succeeded);
        let mut handle = self.handle(status);
        handle.model_selection = Some(ModelSelectionReceipt {
            selected: Some(selected),
            effect_scope: "session".to_owned(),
            default_persistence: "persisted".to_owned(),
        });
        Box::pin(async move { Ok(handle) })
    }

    fn create_session(
        &self,
        _host_id: &str,
        _input: CreateSessionInput,
        _instance_id: Option<&str>,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        if self.behavior.create_revoked {
            return Box::pin(async { Err(CoreError::Revoked) });
        }
        let id = self.next_id();
        let session_id = format!("session-created-{id}");
        let summary = SessionSummary {
            session_id: session_id.clone(),
            title: "New session".to_owned(),
            cwd: String::new(),
            created_at_unix_ms: self.scenario.now_unix_ms,
            updated_at_unix_ms: self.scenario.now_unix_ms,
            running: false,
            agent_available: true,
            blank: true,
            parent_session_id: String::new(),
            origin: "native".to_owned(),
            history_cursor: String::new(),
            source_capabilities: Some(capabilities(false)),
            queued_prompts: 0,
            archived: false,
            instance_id: "agent-1".to_owned(),
            needs_confirmation: false,
        };
        self.created_sessions
            .lock()
            .expect("created sessions")
            .insert(session_id.clone(), summary);
        let mut handle = self.handle(OnlineStatus::Succeeded);
        handle.lifecycle_receipt = Some(LifecycleReceipt {
            session_id,
            parent_session_id: None,
            operation: "create".to_owned(),
            disposition: "READY".to_owned(),
            warning_code: None,
            operation_id: None,
            phase: None,
            reason_code: None,
            retryable: false,
            reconcile_mode: None,
            reconcile_key: None,
            warning_detail: None,
            session: None,
        });
        Box::pin(async move { Ok(handle) })
    }

    fn fork_session(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<ForkOutcome>> {
        let parent = key.session_id.clone();
        let child_id = format!("{parent}-fork");
        let mut child = self.known_session(key).unwrap_or_else(|| {
            session(
                &parent,
                "Forked session",
                "/work/whalerein",
                self.scenario.now_unix_ms,
                false,
            )
        });
        child.session_id = child_id.clone();
        child.parent_session_id = parent.clone();
        child.blank = true;
        self.created_sessions
            .lock()
            .expect("created sessions")
            .insert(child_id.clone(), child);
        let mut handle = self.handle(OnlineStatus::Succeeded);
        handle.lifecycle_receipt = Some(LifecycleReceipt {
            session_id: child_id,
            parent_session_id: Some(parent),
            operation: "fork".to_owned(),
            disposition: "READY".to_owned(),
            warning_code: None,
            operation_id: None,
            phase: None,
            reason_code: None,
            retryable: false,
            reconcile_mode: None,
            reconcile_key: None,
            warning_detail: None,
            session: None,
        });
        Box::pin(async move {
            Ok(ForkOutcome {
                handle,
                working_directory: Some("/work/whalerein".to_owned()),
                working_directory_error: None,
            })
        })
    }

    fn load_history(
        &self,
        key: &SessionKey,
        continuation: Option<String>,
    ) -> BoxFuture<'_, CoreResult<HistoryPage>> {
        if self.behavior.session_history_revoked {
            return Box::pin(async { Err(CoreError::Revoked) });
        }
        let session = key.clone();
        let messages = self.scenario.history.clone();
        let short = self.behavior.short_history;
        let paged = self.behavior.paged_history;
        let page = if paged {
            let start = continuation
                .as_ref()
                .map(|continuation| continuation.to_string())
                .and_then(|token| token.parse::<usize>().ok())
                .unwrap_or(messages.len().saturating_sub(50));
            paged_page(&messages, start)
        } else if short {
            let mut counter = self.history_counter.lock().expect("history counter");
            match continuation {
                None => HistoryPage {
                    source: HistorySource::Online,
                    projection: "projection".to_owned(),
                    complete: false,
                    messages: messages
                        .iter()
                        .filter(|message| message.message_id == "short-3")
                        .cloned()
                        .collect(),
                    activities: Vec::new(),
                    continuation: Some("short-older-1".parse().expect("short continuation")),
                },
                Some(_) => {
                    *counter += 1;
                    if *counter == 1 {
                        return Box::pin(async move {
                            Err(CoreError::NotFound("short history read".into()))
                        });
                    }
                    let (id, next): (&str, Option<HistoryContinuation>) = if *counter == 2 {
                        (
                            "short-2",
                            Some("short-older-2".parse().expect("short continuation")),
                        )
                    } else {
                        ("short-1", None)
                    };
                    HistoryPage {
                        source: HistorySource::Online,
                        projection: "projection".to_owned(),
                        complete: next.is_none(),
                        messages: vec![fixture_message(
                            id,
                            MessageRole::Assistant,
                            &format!("Short history {id}"),
                            1_761_000_000_000 - (*counter as i64) * 1_000,
                        )],
                        activities: Vec::new(),
                        continuation: next,
                    }
                }
            }
        } else {
            HistoryPage {
                source: HistorySource::Online,
                projection: "projection".to_owned(),
                complete: true,
                messages,
                activities: Vec::new(),
                continuation: None,
            }
        };
        Box::pin(async move {
            let _ = HistoryPageRequest::new(session);
            Ok(page)
        })
    }

    fn send_message(
        &self,
        key: &SessionKey,
        text: &str,
        _delivery: DeliveryMode,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        if self.behavior.send_revoked {
            return Box::pin(async { Err(CoreError::Revoked) });
        }
        if self.behavior.send_quota_blocked {
            let retry_after_ms = self.behavior.quota_retry_after_ms;
            return Box::pin(async move {
                Err(crate::api::CoreError::QuotaExhausted {
                    meter: None,
                    reset_at: None,
                    retry_after_ms,
                })
            });
        }
        let status = if self.behavior.send_rejected {
            OnlineStatus::Rejected
        } else if self.behavior.send_uncertain {
            OnlineStatus::Unknown
        } else {
            OnlineStatus::Succeeded
        };
        let mut handle = self.handle(status);
        let id = self.next_id();
        if self.behavior.send_rejected || self.behavior.send_uncertain {
            handle.message_id = None;
        } else {
            handle.message_id = Some(format!("committed-{id}"));
        }
        handle.delivery_id = Some(format!("delivery-{id}"));
        let backend = self.self_ref.lock().ok().and_then(|weak| weak.upgrade());
        let behavior = self.behavior.clone();
        let scenario_state = self.scenario.clone();
        let echo_id = {
            let mut counter = self.echo_counter.lock().expect("echo counter");
            *counter += 1;
            *counter
        };
        if self.behavior.echo_user {
            handle.message_id = Some(format!("msg-echo-cmd-{echo_id:04}"));
        }
        if self.behavior.send_uncertain {
            *self.uncertain_command.lock().expect("uncertain command") = Some((
                handle.command_id.clone(),
                handle.request_id.clone(),
                std::time::Instant::now(),
            ));
        }
        let last_history_at = self
            .scenario
            .history
            .last()
            .map(|message| message.authored_at_unix_ms)
            .unwrap_or(0);
        let now_unix_ms = self.scenario.now_unix_ms.max(last_history_at + 1_000);
        let key = key.clone();
        let text = text.to_owned();
        Box::pin(async move {
            if let Some(backend) = backend {
                tokio::spawn(async move {
                    if behavior.run_after_send {
                        let running = SessionState {
                            session: Some(key.clone()),
                            live_epoch: "scenario".to_owned(),
                            revision: 2,
                            history_head: String::new(),
                            projection_id: "projection".to_owned(),
                            run_phase: RunPhase::Running,
                            approvals: scenario_state.approvals.iter().map(core_approval).collect(),
                            approvals_loaded: true,
                        };
                        backend.push_view_update(&key, ViewUpdate::State(running));
                        tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
                        let idle = SessionState {
                            session: Some(key.clone()),
                            live_epoch: "scenario".to_owned(),
                            revision: 3,
                            history_head: String::new(),
                            projection_id: "projection".to_owned(),
                            run_phase: RunPhase::Idle,
                            approvals: scenario_state.approvals.iter().map(core_approval).collect(),
                            approvals_loaded: true,
                        };
                        backend.push_view_update(&key, ViewUpdate::State(idle));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                    if behavior.echo_user {
                        backend.push_view_update(
                            &key,
                            ViewUpdate::Message {
                                message: fixture_message(
                                    &format!("msg-echo-cmd-{echo_id:04}"),
                                    MessageRole::User,
                                    &text,
                                    now_unix_ms + id as i64,
                                ),
                                origin: None,
                                preview_prefix: None,
                            },
                        );
                    }
                    if let Some(stream) = behavior.stream_text.as_deref() {
                        backend.push_view_update(
                            &key,
                            ViewUpdate::Preview {
                                attempt: AttemptRef {
                                    live_epoch: "fixture".to_owned(),
                                    attempt_id: format!("attempt-{id}"),
                                },
                                block_id: format!("preview-{id}"),
                                kind: crate::conversation::BlockKind::Text,
                                text: stream.to_owned(),
                                replace: false,
                                incomplete: true,
                            },
                        );
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(6_000)).await;
                    if let Some(reply) = behavior.reply_text.as_deref() {
                        backend.push_view_update(
                            &key,
                            ViewUpdate::Message {
                                message: fixture_message(
                                    &format!("reply-{id}"),
                                    MessageRole::Assistant,
                                    reply,
                                    now_unix_ms + 10_000_000 + id as i64,
                                ),
                                origin: None,
                                preview_prefix: None,
                            },
                        );
                    }
                });
            }
            Ok(handle)
        })
    }

    fn load_cached_history(
        &self,
        _key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Option<Vec<ConversationMessage>>>> {
        let messages = self
            .behavior
            .cached_history
            .then(|| self.scenario.history.clone());
        Box::pin(async move { Ok(messages) })
    }

    fn recover_send(
        &self,
        key: &SessionKey,
        operation_id: &str,
    ) -> BoxFuture<'_, CoreResult<Option<SendFollowResult>>> {
        let session = key.clone();
        let pending = self
            .uncertain_command
            .lock()
            .expect("uncertain command")
            .clone();
        let attempt = {
            let mut reads = self.recover_reads.lock().expect("recover reads");
            let attempt = *reads;
            *reads += 1;
            attempt
        };
        let fails_once = self.behavior.recover_read_fails_once && attempt == 0;
        let authored_at = self.scenario.now_unix_ms + 1_000;
        let operation_id = operation_id.to_owned();
        Box::pin(async move {
            let Some((command_id, request_id, _started)) = pending else {
                return Ok(None);
            };
            if request_id != operation_id {
                return Ok(None);
            }
            let receipt = CommandHandle {
                request_id,
                command_id,
                status: OnlineStatus::Succeeded,
                message_id: None,
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            };
            if fails_once {
                return Ok(Some(SendFollowResult {
                    operation_id: operation_id.clone(),
                    session: session.clone(),
                    reply: Some(crate::api::SendReply::Uncertain),
                    receipt: Some(receipt),
                    message: None,
                    read_error: Some(AppError::from_code("timeout")),
                }));
            }
            Ok(Some(SendFollowResult {
                operation_id: operation_id.clone(),
                session: session.clone(),
                reply: Some(crate::api::SendReply::Committed {
                    reference: crate::history::MessageReference::new(
                        session.clone(),
                        format!("recovered-message-{operation_id}"),
                        "scenario-locator",
                        "scenario-projection",
                    )
                    .expect("scenario reference"),
                }),
                receipt: Some(receipt),
                message: Some(fixture_message(
                    &format!("recovered-{operation_id}"),
                    MessageRole::Assistant,
                    "recovered reply",
                    authored_at,
                )),
                read_error: None,
            }))
        })
    }

    fn recover_retained_send(
        &self,
        operation_id: &str,
        follow: bool,
    ) -> BoxFuture<'_, CoreResult<Option<SendFollowResult>>> {
        // Scenario operations carry their own session in the journal.
        let retained = self
            .scenario
            .retained_operations
            .retained
            .iter()
            .find(|operation| operation.operation_id == operation_id)
            .cloned();
        let Some(operation) = retained else {
            return self.recover_send(
                &SessionKey {
                    host_id: self.scenario.host_id.clone(),
                    session_id: self.scenario.active_session.clone().unwrap_or_default(),
                },
                operation_id,
            );
        };
        let (Some(host_id), Some(session_id)) =
            (operation.host_id.clone(), operation.session_id.clone())
        else {
            return Box::pin(async { Ok(None) });
        };
        let key = SessionKey {
            host_id,
            session_id,
        };
        let pending_matches = self
            .uncertain_command
            .lock()
            .ok()
            .and_then(|pending| {
                pending
                    .as_ref()
                    .map(|(_, request_id, _)| request_id.clone())
            })
            .is_some_and(|request_id| request_id == operation_id);
        if pending_matches {
            return self.recover_send(&key, operation_id);
        }
        let operation_id = operation_id.to_owned();
        let authored_at = self.scenario.now_unix_ms + 1_000;
        Box::pin(async move {
            let receipt = CommandHandle {
                request_id: operation_id.clone(),
                command_id: format!("command-{operation_id}"),
                status: OnlineStatus::Succeeded,
                message_id: None,
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            };
            let reply = if follow {
                Some(crate::api::SendReply::Committed {
                    reference: crate::history::MessageReference::new(
                        key.clone(),
                        format!("recovered-message-{operation_id}"),
                        "scenario-locator",
                        "scenario-projection",
                    )
                    .expect("scenario reference"),
                })
            } else {
                None
            };
            Ok(Some(SendFollowResult {
                operation_id: operation_id.clone(),
                session: key,
                reply,
                receipt: Some(receipt),
                message: follow.then(|| {
                    fixture_message(
                        &format!("recovered-{operation_id}"),
                        MessageRole::Assistant,
                        "recovered reply",
                        authored_at,
                    )
                }),
                read_error: None,
            }))
        })
    }

    fn read_history_message(
        &self,
        reference: &crate::history::MessageReference,
    ) -> BoxFuture<'_, CoreResult<ConversationMessage>> {
        let message = fixture_message(
            reference.message_id(),
            MessageRole::Assistant,
            "recovered reply",
            self.scenario.now_unix_ms + 2_000,
        );
        Box::pin(async move { Ok(message) })
    }

    fn load_cached_message_count(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<u32>> {
        let count = if self.behavior.cached_history {
            u32::try_from(self.scenario.history.len()).unwrap_or(u32::MAX)
        } else {
            0
        };
        Box::pin(async move { Ok(count) })
    }

    fn refresh_command(
        &self,
        _key: &SessionKey,
        command_id: &str,
    ) -> BoxFuture<'_, CoreResult<Option<CommandHandle>>> {
        let command_id = command_id.to_owned();
        let pending = self
            .uncertain_command
            .lock()
            .expect("uncertain command")
            .clone();
        Box::pin(async move {
            let Some((id, _, started)) = pending else {
                return Ok(None);
            };
            if id != command_id || started.elapsed() < std::time::Duration::from_secs(2) {
                return Ok(None);
            }
            let mut handle = CommandHandle {
                request_id: "req-refresh".to_owned(),
                command_id: id,
                status: OnlineStatus::Succeeded,
                message_id: None,
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            };
            handle.request_id = "req-refresh".to_owned();
            Ok(Some(handle))
        })
    }

    fn send_message_with_attachments(
        &self,
        _operation_id: &str,
        key: &SessionKey,
        text: &str,
        delivery: DeliveryMode,
        _attachments: &SendAttachments,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        self.send_message(key, text, delivery)
    }

    fn load_queue(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<PendingQueue>> {
        let queue = self.scenario.queue.clone();
        Box::pin(async move { Ok(queue) })
    }

    fn mutate_queue(
        &self,
        _key: &SessionKey,
        _item_id: &str,
        _action: PendingQueueAction,
        _text: &str,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let status = self
            .behavior
            .queue_command
            .unwrap_or(OnlineStatus::Succeeded);
        let handle = self.handle(status);
        Box::pin(async move { Ok(handle) })
    }

    fn interrupt(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let status = self
            .behavior
            .interrupt_command
            .unwrap_or(OnlineStatus::Succeeded);
        let handle = self.handle(status);
        Box::pin(async move { Ok(handle) })
    }

    fn wait_for_quiescence(
        &self,
        key: &SessionKey,
        _timeout_ms: u64,
    ) -> BoxFuture<'_, CoreResult<crate::api::WaitObservation>> {
        let observation = crate::api::WaitObservation {
            session_id: key.session_id.clone(),
            reason: crate::api::WaitReason::Idle,
            state: crate::api::WaitState {
                active: false,
                running: false,
                queue_available: false,
                pending_input: Vec::new(),
            },
        };
        Box::pin(async move { Ok(observation) })
    }

    fn resolve_approval(
        &self,
        _host_id: &str,
        _approval_id: &str,
        _approve: bool,
        _digest: &[u8],
        _version: i64,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        if self.behavior.approval_changed_once {
            let mut attempts = self.approval_attempts.lock().expect("approval attempts");
            *attempts += 1;
            if *attempts == 1 {
                return Box::pin(
                    async move { Err(CoreError::Conflict("approval changed".into())) },
                );
            }
        }
        let status = self
            .behavior
            .approval_command
            .unwrap_or(OnlineStatus::Succeeded);
        let handle = self.handle(status);
        Box::pin(async move { Ok(handle) })
    }

    fn refresh_approvals(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<Vec<ApprovalInfo>>> {
        let approvals = if self.behavior.approval_conflict_empty {
            Vec::new()
        } else {
            self.scenario.approvals.clone()
        };
        Box::pin(async move { Ok(approvals) })
    }

    fn answer_questions(
        &self,
        key: &SessionKey,
        batch: &QuestionBatchInfo,
        _answers: Vec<QuestionAnswer>,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let batch_id = batch.batch_id.clone();
        let key = key.clone();
        let delay_removal = self.behavior.delay_question_removal;
        let status = self
            .behavior
            .question_command
            .unwrap_or(OnlineStatus::Succeeded);
        let accepted_for_removal = matches!(
            status,
            OnlineStatus::Succeeded | OnlineStatus::HostAccepted | OnlineStatus::Received
        );
        let settled = QuestionBatchInfo {
            phase: "QUESTION_SETTLED".to_owned(),
            answerable: false,
            ..batch.clone()
        };
        let backend = self.self_ref.lock().ok().and_then(|weak| weak.upgrade());
        if accepted_for_removal {
            if let Some(backend) = backend {
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    if delay_removal {
                        let view = QuestionView::current(
                            QuestionStamp {
                                observation_epoch: "scenario".to_owned(),
                                revision: 2,
                            },
                            vec![settled],
                        );
                        backend.push_questions(&key, view);
                        tokio::time::sleep(std::time::Duration::from_millis(6_000)).await;
                    }
                    let removed = QuestionView::current(
                        QuestionStamp {
                            observation_epoch: "scenario".to_owned(),
                            revision: 2,
                        },
                        Vec::new(),
                    );
                    backend.push_questions(&key, removed);
                });
            }
        }
        let mut handle = self.handle(status);
        handle.question_receipt = Some(crate::api::QuestionReceiptInfo {
            batch_id,
            phase: "QUESTION_SETTLED".to_owned(),
        });
        Box::pin(async move { Ok(handle) })
    }

    fn observe(
        &self,
        key: &SessionKey,
        interests: ObservationInterests,
    ) -> BoxFuture<'_, CoreResult<SessionSubscription>> {
        if self.behavior.session_history_revoked {
            return Box::pin(async { Err(CoreError::Revoked) });
        }
        let key = key.clone();
        let scenario = self.scenario.clone();
        let id = Self::key_id(&key);
        let (sender, events) = mpsc::channel(128);
        let session_id = key.session_id.clone();
        let running = scenario
            .sessions
            .iter()
            .find(|session| session.session_id == session_id)
            .is_some_and(|session| session.running);
        if interests.conversation {
            let page = if self.behavior.history_pending {
                // A cached window is visible while the authoritative online
                // baseline never lands: the page is live but still `Syncing`.
                HistoryPage {
                    source: HistorySource::Cache,
                    projection: "projection".to_owned(),
                    complete: false,
                    messages: scenario.history.clone(),
                    activities: Vec::new(),
                    continuation: Some(
                        "pending-online"
                            .parse()
                            .expect("pending history continuation"),
                    ),
                }
            } else if self.behavior.paged_history {
                paged_page(&scenario.history, scenario.history.len().saturating_sub(50))
            } else if self.behavior.short_history {
                HistoryPage {
                    source: HistorySource::Online,
                    projection: "projection".to_owned(),
                    complete: false,
                    messages: scenario
                        .history
                        .iter()
                        .filter(|message| message.message_id == "short-3")
                        .cloned()
                        .collect(),
                    activities: Vec::new(),
                    continuation: Some(
                        "short-older-1".parse().expect("short history continuation"),
                    ),
                }
            } else {
                HistoryPage {
                    source: HistorySource::Online,
                    projection: "projection".to_owned(),
                    complete: true,
                    messages: scenario.history.clone(),
                    activities: Vec::new(),
                    continuation: None,
                }
            };
            let state = SessionState {
                session: Some(key.clone()),
                live_epoch: "scenario".to_owned(),
                revision: 1,
                history_head: String::new(),
                projection_id: "projection".to_owned(),
                run_phase: if running {
                    RunPhase::Running
                } else {
                    RunPhase::Idle
                },
                approvals: scenario.approvals.iter().map(core_approval).collect(),
                approvals_loaded: true,
            };
            let _ = sender.try_send(event_payload(
                &key,
                SessionEventPayload::Conversation(ViewUpdate::State(state)),
            ));
            let _ = sender.try_send(event_payload(
                &key,
                SessionEventPayload::HistorySnapshot(HistorySnapshot {
                    page,
                    continuity: HistoryContinuity::Replacement,
                }),
            ));
        }
        if interests.questions {
            let batches = scenario.questions.clone();
            let view = if batches.is_empty() {
                QuestionView::current(
                    QuestionStamp {
                        observation_epoch: "scenario".to_owned(),
                        revision: 1,
                    },
                    Vec::new(),
                )
            } else {
                QuestionView::current(
                    QuestionStamp {
                        observation_epoch: "scenario".to_owned(),
                        revision: 1,
                    },
                    batches,
                )
            };
            let _ = sender.try_send(event_payload(&key, SessionEventPayload::Questions(view)));
        }
        {
            let mut senders = self.senders.lock().expect("scenario senders");
            senders.insert(id.clone(), sender);
        }
        if self.behavior.watch_ended_on_open
            && self
                .watch_ended_pending
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            let backend = self.self_ref.lock().ok().and_then(|weak| weak.upgrade());
            if let Some(backend) = backend {
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(1_000)).await;
                    backend
                        .senders
                        .lock()
                        .expect("scenario senders")
                        .remove(&id);
                });
            }
        }
        if self.behavior.stream_on_open {
            let backend = self.self_ref.lock().ok().and_then(|weak| weak.upgrade());
            let key = key.clone();
            let now_unix_ms = self.scenario.now_unix_ms;
            if let Some(backend) = backend {
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
                    let _ = backend.push_view_update(
                        &key,
                        ViewUpdate::Preview {
                            attempt: AttemptRef {
                                live_epoch: "fixture".to_owned(),
                                attempt_id: "attempt-live".to_owned(),
                            },
                            block_id: "preview-live".to_owned(),
                            kind: crate::conversation::BlockKind::Text,
                            text: "Streaming fixture reply".to_owned(),
                            replace: false,
                            incomplete: true,
                        },
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(10_000)).await;
                    let _ = backend.push_view_update(
                        &key,
                        ViewUpdate::Message {
                            message: fixture_message(
                                "msg-live-0001",
                                MessageRole::Assistant,
                                "Completed fixture reply",
                                now_unix_ms + 10_000,
                            ),
                            origin: None,
                            preview_prefix: None,
                        },
                    );
                });
            }
        }
        Box::pin(async move { Ok(SessionSubscription { events }) })
    }

    fn load_diagnostics(&self) -> BoxFuture<'_, CoreResult<DiagnosticsSnapshot>> {
        if self.behavior.diagnostics_revoked {
            return Box::pin(async { Err(CoreError::Revoked) });
        }
        let cleared = self
            .diagnostics_cleared
            .load(std::sync::atomic::Ordering::SeqCst);
        let summary = if cleared {
            String::new()
        } else {
            self.scenario.diagnostics_summary.clone()
        };
        Box::pin(async move {
            Ok(DiagnosticsSnapshot {
                schema: "whalerein/diagnostics/v1".to_owned(),
                capture_id: "scenario-capture".to_owned(),
                capture_time_unix_ms: 1_700_000_500_000,
                bytes: b"scenario report".to_vec(),
                text: "scenario report".to_owned(),
                summary,
                redaction_fields: vec!["host".to_owned()],
                last_failure_code: None,
                last_failure_layer: None,
                last_failure_stage: None,
                core_version: "0.1.0".to_owned(),
                protocol_version: None,
                address: None,
                fields: Vec::new(),
                hosts: vec![DiagnosticsHost {
                    label: "host-1".to_owned(),
                    host_ref: "local".to_owned(),
                    connection_state: "connected".to_owned(),
                }],
            })
        })
    }

    fn refresh_diagnostics(&self) -> BoxFuture<'_, CoreResult<DiagnosticsSnapshot>> {
        self.load_diagnostics()
    }

    fn export_diagnostics(&self, path: &str) -> BoxFuture<'_, CoreResult<ExportManifest>> {
        let path = path.to_owned();
        Box::pin(async move {
            Ok(ExportManifest {
                schema: "whalerein/diagnostics/v1".to_owned(),
                path,
                fields: Vec::new(),
                redactions: vec!["host".to_owned()],
                bytes: 15,
                capture_id: "scenario-capture".to_owned(),
                capture_time_unix_ms: 1_700_000_500_000,
            })
        })
    }

    fn download_attachment(
        &self,
        request: AttachmentRequest,
        progress: mpsc::UnboundedSender<DownloadProgress>,
        _cancellation: Cancellation,
    ) -> BoxFuture<'_, CoreResult<DownloadOutcome>> {
        Box::pin(async move {
            let materialize = self.scenario.materialize_attachments;
            let bytes = if materialize {
                super::catalog::scenario_png_bytes().len() as u64
            } else {
                5
            };
            let _ = progress.send(DownloadProgress {
                received: 0,
                total: bytes,
            });
            let _ = progress.send(DownloadProgress {
                received: bytes,
                total: bytes,
            });
            let name = request
                .file_name
                .clone()
                .unwrap_or_else(|| "attachment.bin".to_owned());
            let path = std::path::Path::new(&request.destination)
                .join(&name)
                .to_string_lossy()
                .into_owned();
            if materialize {
                // The Debug UI fixture writes a deterministic PNG so the real
                // inline-image -> lightbox path can run without a Host.
                if let Some(parent) = std::path::Path::new(&path).parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(&path, super::catalog::scenario_png_bytes());
            }
            Ok(DownloadOutcome {
                path: path.into(),
                name,
                bytes,
                sha256: "sha".to_owned(),
                media_type: "image/png".to_owned(),
                verified: true,
            })
        })
    }
}

pub fn scenario_attempt(attempt_id: &str) -> AttemptRef {
    AttemptRef {
        live_epoch: "scenario".to_owned(),
        attempt_id: attempt_id.to_owned(),
    }
}
fn paged_page(messages: &[ConversationMessage], start: usize) -> HistoryPage {
    let end = start.saturating_add(50).min(messages.len());
    let start = start.min(end);
    let previous = start.saturating_sub(50);
    HistoryPage {
        source: HistorySource::Online,
        projection: "projection".to_owned(),
        complete: start == 0,
        messages: messages[start..end].to_vec(),
        activities: Vec::new(),
        continuation: (start > 0).then(|| {
            previous
                .to_string()
                .parse()
                .expect("paged history continuation")
        }),
    }
}

fn fixture_message(id: &str, role: MessageRole, text: &str, at: i64) -> ConversationMessage {
    ConversationMessage {
        message_id: id.to_owned(),
        role,
        blocks: vec![crate::conversation::ContentBlock {
            block_id: format!("{id}-text"),
            content: Some(crate::conversation::content_block::Content::Text(
                crate::conversation::content_block::TextContent {
                    text: text.to_owned(),
                },
            )),
        }],
        authored_at_unix_ms: at,
        delivery_id: None,
    }
}
