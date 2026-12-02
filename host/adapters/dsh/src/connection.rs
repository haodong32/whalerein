//! One verified live DSH Web connection.
//!
//! All session operations go through DSH's authorized Web API. Approvals are
//! the one exception: they are arbitrated by the thin plugin and cross the
//! local bridge channel. This type has no Web reply path for approvals.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};

use whalerein_hub::{
    approval_digest_v2, digest_hex, AdapterError, AgentConnection, ApprovalRequest, CapabilitySet,
    Completeness, Decision, ExecutionOutcome, HistoryCursor, HistoryMessage, HistoryPage,
    InstanceIdentity, Interests, ModelCatalog, ModelOption, NativeCommand, NativeSessionId,
    NativeTurnId, OperationKind, QuestionAnswer, QuestionRequest, QueueEntry, Receipt, RejectCode,
    RuntimeState, ScopeProof, SessionPage, SessionSummary, SourceEvent, TurnInput, WatchStream,
};

use crate::announce::{list_announcements, Announcement};
use crate::channel::{ApprovalSubscription, ChannelError, HelloOk, LocalChannel, SubscriptionPoll};
use crate::events::{
    committed_question_result, pending_by_call_id, preview_from_frame, question_guard,
    question_requests, split_native_question_id, PreviewEvent, Projection,
};
use crate::paths::redact_path;
use crate::protocol::{
    decision_outcome, reject, ApprovalNotice, ChannelOp, DecisionWire, WireEventsPage,
    WireModelCatalog, WireProjection, WireProjectionHints, WireQuestionProjection,
    WireSessionEvent, WireSessionList, WireSessionState, WireSessionSummary,
};
use crate::web::{WebError, WebPeerSession};

/// How long `answer_question` waits for DSH to commit the recorded result.
const QUESTION_COMMIT_WAIT: Duration = Duration::from_secs(5);
const QUESTION_COMMIT_POLL: Duration = Duration::from_millis(100);

/// Run a command-shaped Remote call and return its value, or propagate a typed
/// rejection/uncertainty from the caller.
macro_rules! command_value {
    ($this:expr, $endpoint:expr, $payload:expr) => {
        match $this.command_call($endpoint, $payload).await {
            Ok(value) => value,
            Err(outcome) => return Ok(outcome),
        }
    };
}

pub struct DshConnection {
    identity: InstanceIdentity,
    capabilities: CapabilitySet,
    home: PathBuf,
    hub_id: String,
    profile: String,
    registration: String,
    hello: HelloOk,
    web: Mutex<Option<Arc<WebPeerSession>>>,
}

impl std::fmt::Debug for DshConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DshConnection")
            .field("registration", &self.identity.registration)
            .field("incarnation", &self.identity.incarnation)
            .field("capabilities", &self.capabilities)
            .finish_non_exhaustive()
    }
}

impl DshConnection {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        identity: InstanceIdentity,
        capabilities: CapabilitySet,
        home: PathBuf,
        hub_id: String,
        profile: String,
        registration: String,
        hello: HelloOk,
        web: Arc<WebPeerSession>,
    ) -> Self {
        Self {
            identity,
            capabilities,
            home,
            hub_id,
            profile,
            registration,
            hello,
            web: Mutex::new(Some(web)),
        }
    }

    pub fn profile(&self) -> &str {
        &self.profile
    }

    pub fn bridge_version(&self) -> &str {
        &self.hello.bridge_version
    }

    pub fn dsh_version(&self) -> &str {
        &self.hello.dsh_version
    }

    /// Re-resolve the live announcement for this registration. It may move to a
    /// new loopback port after a restart; the incarnation must still match.
    fn current_announcement(&self) -> Result<Announcement, AdapterError> {
        let live = list_announcements(&self.home)
            .into_iter()
            .map(|(_, announcement)| announcement)
            .find(|announcement| {
                announcement.registration_id == self.registration
                    && announcement.instance_id == self.hello.instance_id
            });
        match live {
            Some(announcement) => Ok(announcement),
            None => Err(AdapterError::Transport(format!(
                "DSH instance {} is no longer announcing; reattach required",
                self.identity.incarnation
            ))),
        }
    }

    async fn channel(&self) -> Result<LocalChannel, AdapterError> {
        let announcement = self.current_announcement()?;
        LocalChannel::connect(&self.home, &announcement, &self.hub_id)
            .await
            .map_err(channel_error)
    }

    /// Cached authenticated Web session, or a fresh launch exchange.
    async fn web(&self) -> Result<Arc<WebPeerSession>, AdapterError> {
        {
            let guard = self.web.lock().await;
            if let Some(session) = guard.as_ref() {
                return Ok(session.clone());
            }
        }
        let mut channel = self.channel().await?;
        let peer = channel.web_peer().await.map_err(channel_error)?;
        let session = WebPeerSession::connect(&peer, &self.hello.instance_id)
            .await
            .map_err(web_error)?;
        let session = Arc::new(session);
        let mut guard = self.web.lock().await;
        *guard = Some(session.clone());
        Ok(session)
    }

    /// Unary call with exactly one re-authentication attempt. A `401` proves the
    /// call was refused before dispatch, so retrying is safe there and only
    /// there. A transport error is never retried.
    async fn call(&self, endpoint: &str, payload: Value) -> Result<Value, AdapterError> {
        // The incarnation must still be the one this handle was attached to; a
        // cached Web session may outlive its announcement.
        self.current_announcement()?;
        let session = self.web().await?;
        match session.call(endpoint, payload.clone()).await {
            Ok(value) => Ok(value),
            Err(WebError::Unauthorized) => {
                self.reset_web().await;
                let session = self.web().await?;
                session.call(endpoint, payload).await.map_err(web_error)
            }
            Err(error) => Err(web_error(error)),
        }
    }

    async fn reset_web(&self) {
        if let Some(session) = self.web.lock().await.take() {
            session.reset_mux().await;
        }
    }

    /// Command-shaped call: source rejection becomes a typed `Rejected`.
    async fn command_call(
        &self,
        endpoint: &str,
        payload: Value,
    ) -> Result<Value, ExecutionOutcome> {
        // A mutation must never dispatch on a stale bridge incarnation. The Web
        // session is cached and may outlive its announcement, so this fence is
        // checked before every command exactly as the unary `call` does.
        if let Err(error) = self.current_announcement() {
            return Err(ExecutionOutcome::Rejected {
                code: RejectCode::StaleTarget,
                detail: error.to_string(),
            });
        }
        let session = match self.web().await {
            Ok(session) => session,
            Err(error) => {
                return Err(ExecutionOutcome::Unknown {
                    detail: error.to_string(),
                })
            }
        };
        let first = session.call(endpoint, payload.clone()).await;
        let result = match first {
            Err(WebError::Unauthorized) => {
                self.reset_web().await;
                match self.web().await {
                    Ok(session) => session.call(endpoint, payload).await,
                    Err(error) => Err(WebError::Stream(error.to_string())),
                }
            }
            other => other,
        };
        match result {
            Ok(value) => Ok(value),
            Err(WebError::Rpc {
                code,
                message,
                endpoint: _,
            }) => Err(reject(rpc_reject_code(&code), message)),
            Err(WebError::Transport) => Err(ExecutionOutcome::Unknown {
                detail: "Web peer connection failed after dispatch".into(),
            }),
            Err(other) => Err(ExecutionOutcome::Unknown {
                detail: format!("Web peer call failed: {}", other.code()),
            }),
        }
    }

    pub async fn create_session(
        &self,
        cwd: Option<&str>,
        agent_preset: Option<&str>,
    ) -> Result<NativeSessionId, AdapterError> {
        if !self.capabilities.contains(&OperationKind::Send) {
            return Err(AdapterError::Unsupported);
        }
        let mut request = serde_json::Map::new();
        if let Some(cwd) = cwd {
            request.insert("cwd".into(), Value::String(cwd.to_string()));
        }
        if let Some(preset) = agent_preset {
            request.insert("agentPreset".into(), Value::String(preset.to_string()));
        }
        let value = self
            .call("session/create", json!({ "request": request }))
            .await?;
        let session = value
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| AdapterError::Protocol("session/create returned no id".into()))?;
        Ok(NativeSessionId(session.to_string()))
    }

    /// Typed passive wait through `session/wait`. The synthetic Host command
    /// vocabulary has no wait verb yet, so this stays an inherent operation and
    /// is never advertised as an operation kind.
    pub async fn wait(
        &self,
        session: &NativeSessionId,
        timeout_ms: Option<u64>,
        after_seq: Option<i64>,
    ) -> Result<Value, AdapterError> {
        let mut request = serde_json::Map::new();
        request.insert("sessionId".into(), Value::String(session.0.clone()));
        if let Some(timeout) = timeout_ms {
            request.insert("timeoutMs".into(), json!(timeout));
        }
        if let Some(seq) = after_seq {
            request.insert("afterSeq".into(), json!(seq));
        }
        self.call("session/wait", json!({ "request": request }))
            .await
    }

    /// Live assistant previews. Committed output still arrives through history;
    /// dropping the stream cancels the subscription.
    pub async fn previews(&self, session: &NativeSessionId) -> Result<PreviewStream, AdapterError> {
        if !self.capabilities.contains(&OperationKind::Watch) {
            return Err(AdapterError::Unsupported);
        }
        self.current_announcement()?;
        let web = self.web().await?;
        let mux = web.mux().await.map_err(web_error)?;
        let stream = mux
            .open(
                "session/follow",
                json!({
                    "args": {
                        "request": {
                            "address": {"kind": "session", "sessionId": session.0},
                            "assistantStream": true,
                        }
                    }
                }),
                64,
            )
            .await
            .map_err(web_error)?;
        Ok(PreviewStream { stream })
    }

    async fn question_projection(
        &self,
        session: &NativeSessionId,
    ) -> Result<WireQuestionProjection, AdapterError> {
        let value = self
            .call(
                "session/projections",
                json!({"request": {"sessionId": session.0}}),
            )
            .await?;
        let projection: WireProjection = serde_json::from_value(value)
            .map_err(|_| AdapterError::Protocol("invalid projections value".into()))?;
        let questions = projection.values.get("userQuestions").cloned();
        match questions {
            Some(value) => serde_json::from_value(value)
                .map_err(|_| AdapterError::Protocol("invalid question projection".into())),
            None => Ok(WireQuestionProjection {
                active: vec![],
                settled: vec![],
            }),
        }
    }

    async fn selection(
        &self,
        session: &NativeSessionId,
    ) -> Result<(Option<String>, Option<String>), AdapterError> {
        let value = self
            .call(
                "session/projections",
                json!({"request": {"sessionId": session.0}}),
            )
            .await?;
        let projection: WireProjection = serde_json::from_value(value)
            .map_err(|_| AdapterError::Protocol("invalid projections value".into()))?;
        let selection = projection
            .values
            .get("modelSelection")
            .and_then(|value| value.get("next").or_else(|| value.get("lastUsed")));
        let provider = selection
            .and_then(|value| value.get("provider"))
            .and_then(Value::as_str);
        let model = selection
            .and_then(|value| value.get("model"))
            .and_then(Value::as_str);
        let effort = selection
            .and_then(|value| value.get("reasoningEffort"))
            .and_then(Value::as_str);
        Ok((
            model.map(|model| match provider {
                Some(provider) => format!("{provider}/{model}"),
                None => model.to_string(),
            }),
            effort.map(str::to_string),
        ))
    }

    async fn latest_turn(&self, session: &NativeSessionId) -> Result<Option<u32>, AdapterError> {
        let value = self
            .call(
                "session/events",
                json!({
                    "request": {
                        "address": {"kind": "session", "sessionId": session.0},
                        "maxMessages": 200,
                    }
                }),
            )
            .await?;
        let page: WireEventsPage = serde_json::from_value(value)
            .map_err(|_| AdapterError::Protocol("invalid events page".into()))?;
        let mut latest = None;
        for record in page.records {
            let Some(event) = record.event else { continue };
            if event.kind == "turn/start" {
                if let Some(turn) = event.data.get("turn").and_then(Value::as_u64) {
                    latest = Some(turn as u32);
                }
            }
        }
        Ok(latest)
    }
}

/// Native attachment reference accepted by DSH 0.2.2-rc.1.
///
/// `readImageFile` verifies that width, height and bytes match the stored
/// object, and file reads verify the byte count and the leaf `name`. A
/// reference carrying only an id and media type therefore fails even though
/// the attachment is present, so every known field is forwarded.
fn attachment_open_payload(reference: &whalerein_hub::NativeAttachmentRef) -> String {
    let mut payload = json!({
        "attachmentId": reference.attachment_id,
        "mediaType": reference.media_type,
    });
    if let Some(width) = reference.width {
        payload["width"] = json!(width);
    }
    if let Some(height) = reference.height {
        payload["height"] = json!(height);
    }
    if let Some(bytes) = reference.bytes {
        payload["bytes"] = json!(bytes);
    }
    if let Some(name) = &reference.name {
        payload["name"] = json!(name);
    }
    payload.to_string()
}

#[async_trait]
impl AgentConnection for DshConnection {
    fn identity(&self) -> &InstanceIdentity {
        &self.identity
    }

    fn capabilities(&self) -> &CapabilitySet {
        &self.capabilities
    }

    async fn open_attachment(
        &self,
        _session: &NativeSessionId,
        reference: &whalerein_hub::NativeAttachmentRef,
    ) -> Result<whalerein_hub::SourceAttachment, AdapterError> {
        let mut channel = self.channel().await?;
        let value = channel
            .request(ChannelOp::AttachmentOpen {
                attachment: attachment_open_payload(reference),
            })
            .await
            .map_err(channel_error)?;
        Ok(whalerein_hub::SourceAttachment {
            native_handle: value
                .get("handle")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| AdapterError::Protocol("attachment handle is missing".into()))?
                .to_string(),
            media_type: value
                .get("media_type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            name: value
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            size: value
                .get("size")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
        })
    }

    async fn pull_attachment(
        &self,
        handle: &str,
        offset: u64,
        max_bytes: u32,
    ) -> Result<whalerein_hub::SourceAttachmentChunk, AdapterError> {
        use base64::Engine as _;
        let mut channel = self.channel().await?;
        let value = channel
            .request(ChannelOp::AttachmentPull {
                handle: handle.to_string(),
                offset,
                length: max_bytes,
            })
            .await
            .map_err(channel_error)?;
        let data = value
            .get("data")
            .and_then(serde_json::Value::as_str)
            .map(|value| {
                base64::engine::general_purpose::STANDARD
                    .decode(value)
                    .map_err(|_| AdapterError::Protocol("attachment chunk is not base64".into()))
            })
            .transpose()?
            .ok_or_else(|| AdapterError::Protocol("attachment chunk is missing".into()))?;
        Ok(whalerein_hub::SourceAttachmentChunk {
            data,
            offset: value
                .get("offset")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(offset),
            total_size: value
                .get("total_size")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            final_chunk: value
                .get("final")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            sha256: value
                .get("sha256")
                .and_then(serde_json::Value::as_str)
                .and_then(|value| hex::decode(value).ok()),
        })
    }

    async fn close_attachment(&self, handle: &str, cancel: bool) -> Result<(), AdapterError> {
        let mut channel = self.channel().await?;
        channel
            .request(ChannelOp::AttachmentClose {
                handle: handle.to_string(),
                cancel,
            })
            .await
            .map_err(channel_error)?;
        Ok(())
    }

    async fn list_sessions(&self, cursor: Option<String>) -> Result<SessionPage, AdapterError> {
        if cursor.is_some() {
            // The published `session/list` response has no continuation cursor;
            // a single page for one scope is complete.
            return Ok(SessionPage {
                sessions: vec![],
                next_cursor: None,
                completeness: Completeness::Complete,
            });
        }
        let value = self.call("session/list", json!({ "_request": {} })).await?;
        let list: WireSessionList = serde_json::from_value(value)
            .map_err(|_| AdapterError::Protocol("invalid session list".into()))?;
        let sessions = list
            .items
            .into_iter()
            .map(|row| summary_from_row(&self.identity, row))
            .collect();
        Ok(SessionPage {
            sessions,
            next_cursor: None,
            completeness: Completeness::Complete,
        })
    }

    async fn read_history(
        &self,
        session: &NativeSessionId,
        cursor: Option<HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, AdapterError> {
        let limit = limit.clamp(1, 500) as u64;
        let parsed = parse_read_cursor(cursor.as_ref())?;
        let mut request = serde_json::Map::new();
        request.insert(
            "address".into(),
            json!({"kind": "session", "sessionId": session.0}),
        );
        request.insert("maxMessages".into(), json!(limit));
        let fixed_cut = match parsed {
            Some((cut, before)) => {
                request.insert("throughSeq".into(), json!(cut));
                if before > 0 {
                    request.insert("beforeSeq".into(), json!(before));
                }
                Some(cut)
            }
            None => None,
        };
        let value = self
            .call("session/events", json!({ "request": request }))
            .await?;
        let page: WireEventsPage = serde_json::from_value(value)
            .map_err(|_| AdapterError::Protocol("invalid events page".into()))?;
        let cut = fixed_cut.unwrap_or(page.cursor);
        let mut messages: Vec<HistoryMessage> = Vec::new();
        let mut minimum_seq: Option<i64> = None;
        let mut projection = Projection::default();
        for record in &page.records {
            let Some(event) = record.event.as_ref() else {
                continue;
            };
            let projected = projection.messages(event);
            if !projected.is_empty() {
                minimum_seq = Some(minimum_seq.map_or(event.seq, |seq| seq.min(event.seq)));
                messages.extend(projected);
            }
        }
        let next_cursor = if page.has_more {
            minimum_seq.map(|before| HistoryCursor(format!("v1:{cut}:{before}")))
        } else {
            None
        };
        Ok(HistoryPage {
            messages,
            next_cursor,
            complete: !page.has_more,
        })
    }

    async fn read_state(&self, session: &NativeSessionId) -> Result<RuntimeState, AdapterError> {
        let value = self
            .call(
                "session/state",
                json!({"request": {"sessionId": session.0}}),
            )
            .await?;
        let state: WireSessionState = serde_json::from_value(value)
            .map_err(|_| AdapterError::Protocol("invalid session state".into()))?;
        let (model, effort) = self.selection(session).await?;
        let phase = if state.running {
            "running"
        } else if state.active {
            "idle"
        } else {
            "inactive"
        };
        Ok(RuntimeState {
            session: session.clone(),
            phase: phase.into(),
            turn: None,
            selected_model: model,
            selected_effort: effort,
        })
    }

    async fn watch(
        &self,
        session: &NativeSessionId,
        _interests: Interests,
    ) -> Result<WatchStream, AdapterError> {
        if !self.capabilities.contains(&OperationKind::Watch) {
            return Err(AdapterError::Unsupported);
        }
        self.current_announcement()?;
        let session_id = session.0.clone();
        let web = self.web().await?;
        let request = json!({
            "args": {
                "request": {
                    "address": {"kind": "session", "sessionId": session_id},
                    "assistantStream": true,
                }
            }
        });
        // A separate short connection carries approval events. Keeping it off
        // the session follow stream preserves DSH's single-cookie rule for the
        // mux and keeps the approval path independent from history delivery.
        let approvals = self.channel().await?;
        let approval_channel = approvals.subscribe().await.map_err(channel_error)?;

        let (tx, rx) = mpsc::channel(256);
        // A second handle observes receiver drop without competing with the
        // event sends, so a dropped WatchStream detaches the task promptly even
        // while it is parked on a follow frame.
        let liveness = tx.clone();
        let home = self.home.clone();
        let hub_id = self.hub_id.clone();
        let registration = self.registration.clone();
        let instance = self.hello.instance_id.clone();
        tokio::spawn(async move {
            // Acquire the mux and open the follow stream from the task.
            // Awaiting either here would hold WatchReady behind a previous
            // watch's connection teardown.
            let mux = tokio::select! {
                _ = liveness.closed() => return,
                mux = web.mux() => match mux {
                    Ok(mux) => mux,
                    Err(_error) => return,
                },
            };
            let mut next_follow: Option<_> = None;
            let mut approvals: Option<ApprovalSubscription> = Some(approval_channel);
            let mut live = LiveWatch {
                tx,
                session: session_id.clone(),
                home: home.clone(),
                registration: registration.clone(),
                instance: instance.clone(),
                live_revisions: std::collections::HashMap::new(),
                projection: Projection::default(),
            };
            loop {
                if live.closed() {
                    return;
                }
                let mut follow = match next_follow.take() {
                    Some(follow) => follow,
                    None => {
                        let opened = tokio::select! {
                            _ = liveness.closed() => return,
                            opened = mux.open("session/follow", request.clone(), 128) => opened,
                        };
                        match opened {
                            Ok(follow) => follow,
                            Err(error) => {
                                if !live
                                    .gap(format!("follow reopen failed: {}", error.code()))
                                    .await
                                {
                                    return;
                                }
                                if !live.idle(Duration::from_millis(500)).await {
                                    return;
                                }
                                continue;
                            }
                        }
                    }
                };
                loop {
                    tokio::select! {
                        // Dropping the WatchStream must detach every loop,
                        // including a socket parked with no frames.
                        _ = liveness.closed() => return,
                        frame = follow.next() => {
                            match frame {
                                Some(Ok(value)) => {
                                    if !live.handle_follow(value).await {
                                        return;
                                    }
                                }
                                Some(Err(error)) => {
                                    if !live.gap(format!("follow failed: {}", error.code())).await {
                                        return;
                                    }
                                    break;
                                }
                                None => {
                                    if !live.gap("follow stream ended".into()).await {
                                        return;
                                    }
                                    break;
                                }
                            }
                        }
                        poll = poll_approvals(&mut approvals) => {
                            match poll {
                                Some(Ok(SubscriptionPoll::Event(event))) => {
                                    if !live.handle_approval(event).await {
                                        return;
                                    }
                                }
                                // The idle window elapsed with the channel still
                                // open; approvals are simply quiet.
                                Some(Ok(SubscriptionPoll::Idle)) => {}
                                // The bridge closed the stream. Reattach to the
                                // same incarnation instead of disabling approvals
                                // for the rest of this watch.
                                Some(Ok(SubscriptionPoll::Closed)) => {
                                    approvals = tokio::select! {
                                        _ = liveness.closed() => return,
                                        approvals = resubscribe_approvals(
                                            &home,
                                            &hub_id,
                                            &registration,
                                            &instance,
                                        ) => approvals,
                                    };
                                }
                                Some(Err(error)) => {
                                    if !live
                                        .gap(format!(
                                            "approval subscription failed: {}",
                                            error.code()
                                        ))
                                        .await
                                    {
                                        return;
                                    }
                                    approvals = None;
                                }
                                None => {}
                            }
                        }
                    }
                }
                if !live.idle(Duration::from_millis(250)).await {
                    return;
                }
            }
        });
        Ok(WatchStream { events: rx })
    }

    async fn create_session(
        &self,
        request: whalerein_hub::CreateRequest,
    ) -> Result<whalerein_hub::CreatedSession, AdapterError> {
        let native_id = self
            .create_session(request.cwd.as_deref(), request.preset.as_deref())
            .await?;
        Ok(whalerein_hub::CreatedSession {
            native_id,
            title: String::new(),
        })
    }

    async fn models(&self, _session: &NativeSessionId) -> Result<ModelCatalog, AdapterError> {
        if !self.capabilities.contains(&OperationKind::ListModels) {
            return Err(AdapterError::Unsupported);
        }
        let value = self.call("session/modelCatalog", json!({})).await?;
        let catalog: WireModelCatalog = serde_json::from_value(value)
            .map_err(|_| AdapterError::Protocol("invalid model catalog".into()))?;
        let mut models = Vec::new();
        for group in catalog.groups {
            for model in group.models {
                models.push(ModelOption {
                    id: format!("{}/{}", group.id, model.id),
                    label: if model.name.is_empty() {
                        model.id.clone()
                    } else {
                        model.name
                    },
                    efforts: model
                        .reasoning
                        .as_ref()
                        .map(|reasoning| {
                            reasoning
                                .efforts
                                .iter()
                                .map(|effort| {
                                    if effort.name.is_empty() {
                                        effort.id.clone()
                                    } else {
                                        effort.name.clone()
                                    }
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    default_effort: model
                        .reasoning
                        .as_ref()
                        .and_then(|reasoning| reasoning.default_effort.clone()),
                });
            }
        }
        Ok(ModelCatalog { models })
    }

    async fn queue(
        &self,
        session: &NativeSessionId,
    ) -> Result<whalerein_hub::QueueSnapshot, AdapterError> {
        if !self.capabilities.contains(&OperationKind::QueueList) {
            return Err(AdapterError::Unsupported);
        }
        let value = self
            .call(
                "session/state",
                json!({"request": {"sessionId": session.0}}),
            )
            .await?;
        let state: WireSessionState = serde_json::from_value(value)
            .map_err(|_| AdapterError::Protocol("invalid session state".into()))?;
        let available = state.queue.is_some();
        Ok(whalerein_hub::QueueSnapshot {
            available,
            running: state.running,
            entries: queue_entries(state.queue.unwrap_or_default()),
        })
    }

    async fn approvals(
        &self,
        session: Option<&NativeSessionId>,
    ) -> Result<Vec<ApprovalRequest>, AdapterError> {
        if !self.capabilities.contains(&OperationKind::Approve) {
            return Err(AdapterError::Unsupported);
        }
        let mut channel = self.channel().await?;
        let notices = channel.approvals().await.map_err(channel_error)?;
        Ok(notices
            .into_iter()
            .filter(|notice| match session {
                Some(session) => notice.session_id == session.0,
                None => true,
            })
            .map(approval_from_notice)
            .collect())
    }

    async fn questions(
        &self,
        session: Option<&NativeSessionId>,
    ) -> Result<Vec<QuestionRequest>, AdapterError> {
        if !self.capabilities.contains(&OperationKind::AnswerQuestion) {
            return Err(AdapterError::Unsupported);
        }
        let sessions = match session {
            Some(session) => vec![session.clone()],
            None => {
                let page = self.list_sessions(None).await?;
                page.sessions
                    .into_iter()
                    .take(64)
                    .map(|summary| summary.native_id)
                    .collect()
            }
        };
        let mut out = Vec::new();
        for session in sessions {
            let projection = self.question_projection(&session).await?;
            out.extend(question_requests(
                &self.hello.instance_id,
                &session,
                &projection,
            ));
        }
        Ok(out)
    }

    async fn execute(&self, command: NativeCommand) -> Result<ExecutionOutcome, AdapterError> {
        let operation = match &command {
            NativeCommand::Send { .. } => OperationKind::Send,
            NativeCommand::Interrupt { .. } => OperationKind::Interrupt,
            NativeCommand::Fork { .. } => OperationKind::Fork,
            NativeCommand::SetModel { .. } => OperationKind::SetModel,
            NativeCommand::QueueList { .. } => OperationKind::QueueList,
            NativeCommand::QueueEdit { .. } => OperationKind::QueueEdit,
            NativeCommand::QueueRemove { .. } => OperationKind::QueueRemove,
            NativeCommand::QueuePromote { .. } => OperationKind::QueuePromote,
            NativeCommand::AttachmentOpen { .. } => OperationKind::AttachmentOpen,
            NativeCommand::AttachmentPull { .. } => OperationKind::AttachmentPull,
            NativeCommand::AttachmentClose { .. } => OperationKind::AttachmentClose,
        };
        if !self.capabilities.contains(&operation) {
            return Err(AdapterError::Unsupported);
        }
        match command {
            NativeCommand::Send {
                request_id,
                session,
                input,
            } => {
                let (mode, text, images, expected_turn) = match input {
                    TurnInput::Text(text) => ("queue", text, Vec::new(), None),
                    TurnInput::WithImages { text, images } => ("queue", text, images, None),
                    TurnInput::Steer { turn, text } => ("steer", text, Vec::new(), Some(turn)),
                };
                if text.trim().is_empty() && images.is_empty() {
                    return Ok(reject(RejectCode::InvalidRequest, "empty prompt"));
                }
                if let Some(turn) = expected_turn {
                    let current = self.latest_turn(&session).await?;
                    match turn.0.parse::<u32>() {
                        Ok(expected) if current == Some(expected) => {}
                        Ok(_) => {
                            return Ok(reject(
                                RejectCode::StaleTarget,
                                "the addressed turn is no longer running",
                            ))
                        }
                        Err(_) => {
                            return Ok(reject(RejectCode::InvalidRequest, "turn id is not numeric"))
                        }
                    }
                }
                use base64::Engine as _;
                let mut content = vec![serde_json::json!({"type": "text", "text": text})];
                for image in images {
                    content.push(serde_json::json!({
                        "type": "image",
                        "mediaType": image.media_type,
                        "name": image.name,
                        "data": base64::engine::general_purpose::STANDARD.encode(image.data),
                    }));
                }
                let value = command_value!(
                    self,
                    "session/prompt",
                    json!({
                        "request": {
                            "requestId": request_id,
                            "sessionId": session.0,
                            "mode": mode,
                            "content": content,
                        }
                    })
                );
                let accepted = value
                    .get("accepted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !accepted {
                    return Ok(reject(
                        RejectCode::Conflict,
                        "DSH did not accept the prompt",
                    ));
                }
                Ok(ExecutionOutcome::Confirmed(Receipt {
                    native_receipt: request_id.clone(),
                }))
            }
            NativeCommand::Interrupt { session, turn } => {
                if let Some(turn) = turn {
                    let current = self.latest_turn(&session).await?;
                    if turn.0.parse::<u32>().ok() != current {
                        return Ok(reject(
                            RejectCode::StaleTarget,
                            "the addressed turn is no longer running",
                        ));
                    }
                }
                let value = command_value!(
                    self,
                    "session/cancel",
                    json!({"request": {"sessionId": session.0}})
                );
                let accepted = value
                    .get("accepted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !accepted {
                    return Ok(reject(
                        RejectCode::Conflict,
                        "DSH did not accept cancellation",
                    ));
                }
                Ok(ExecutionOutcome::Confirmed(Receipt {
                    native_receipt: format!("cancel:{}", session.0),
                }))
            }
            NativeCommand::Fork { session, from_turn } => {
                let mut request = serde_json::Map::new();
                request.insert("sessionId".into(), Value::String(session.0.clone()));
                if let Some(turn) = from_turn {
                    let seq = turn
                        .0
                        .parse::<i64>()
                        .map_err(|_| AdapterError::Internal("fork cut is not a seq".into()))?;
                    request.insert("atSeq".into(), json!(seq));
                }
                let value = command_value!(self, "session/fork", json!({"request": request}));
                let child = value
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| AdapterError::Protocol("fork returned no session".into()))?;
                Ok(ExecutionOutcome::Confirmed(Receipt {
                    native_receipt: format!("fork:{child}"),
                }))
            }
            NativeCommand::SetModel {
                session,
                model,
                effort,
            } => {
                let Some((provider, model)) = model.split_once('/') else {
                    return Ok(reject(
                        RejectCode::InvalidRequest,
                        "model id must be provider/model",
                    ));
                };
                let mut request = json!({
                    "sessionId": session.0,
                    "provider": provider,
                    "model": model,
                });
                if let Some(effort) = effort {
                    request["reasoningEffort"] = Value::String(effort);
                }
                let value =
                    command_value!(self, "session/selectModel", json!({"request": request}));
                let selected = value
                    .get("selected")
                    .and_then(|value| value.get("model"))
                    .and_then(Value::as_str)
                    .unwrap_or(model);
                Ok(ExecutionOutcome::Confirmed(Receipt {
                    native_receipt: format!("model:{provider}/{selected}"),
                }))
            }
            NativeCommand::QueueList { .. } => Err(AdapterError::Unsupported),
            NativeCommand::QueueEdit { session, text, .. } if text_is_empty(&text) => {
                let _ = session;
                Ok(reject(RejectCode::InvalidRequest, "empty queue text"))
            }
            NativeCommand::QueueEdit {
                session,
                item,
                text,
            } => {
                if !self
                    .queue(&session)
                    .await?
                    .entries
                    .iter()
                    .any(|entry| entry.native_id == item)
                {
                    return Ok(reject(
                        RejectCode::NotFound,
                        "queue item is no longer pending",
                    ));
                }
                self.update_queue(
                    &session,
                    &item,
                    json!({"kind": "edit", "content": [{"type": "text", "text": text}]}),
                )
                .await
            }
            NativeCommand::QueueRemove { session, item } => {
                if !self
                    .queue(&session)
                    .await?
                    .entries
                    .iter()
                    .any(|entry| entry.native_id == item)
                {
                    return Ok(reject(
                        RejectCode::NotFound,
                        "queue item is no longer pending",
                    ));
                }
                self.update_queue(&session, &item, json!({"kind": "remove"}))
                    .await
            }
            NativeCommand::QueuePromote { session, item } => {
                if !self
                    .queue(&session)
                    .await?
                    .entries
                    .iter()
                    .any(|entry| entry.native_id == item)
                {
                    return Ok(reject(
                        RejectCode::NotFound,
                        "queue item is no longer pending",
                    ));
                }
                self.update_queue(&session, &item, json!({"kind": "steer"}))
                    .await
            }
            NativeCommand::AttachmentOpen { .. }
            | NativeCommand::AttachmentPull { .. }
            | NativeCommand::AttachmentClose { .. } => Err(AdapterError::Unsupported),
        }
    }

    async fn resolve_approval(
        &self,
        request: &ApprovalRequest,
        decision: Decision,
    ) -> Result<ExecutionOutcome, AdapterError> {
        if !self.capabilities.contains(&OperationKind::Approve) {
            return Err(AdapterError::Unsupported);
        }
        let now = now_unix_ms();
        if request.version <= 0 || request.expires_at_unix_ms <= 0 {
            return Ok(reject(
                RejectCode::InvalidRequest,
                "approval request has no version or expiry",
            ));
        }
        if now >= request.expires_at_unix_ms {
            return Ok(reject(RejectCode::Expired, "approval already expired"));
        }
        if request.native_guard.is_empty() || request.native_guard.len() > 256 {
            return Ok(reject(RejectCode::StaleTarget, "approval guard is missing"));
        }
        let mut channel = match self.channel().await {
            Ok(channel) => channel,
            Err(error) => {
                return Ok(ExecutionOutcome::Unknown {
                    detail: format!("approval bridge unavailable: {error}"),
                })
            }
        };
        let result = match channel
            .decide(
                &request.native_id,
                &request.native_guard,
                request.version,
                DecisionWire::from(decision.clone()),
            )
            .await
        {
            Ok(result) => result,
            Err(ChannelError::Rejected(detail)) => {
                return Ok(reject(RejectCode::Conflict, detail));
            }
            Err(_) => {
                return Ok(ExecutionOutcome::Unknown {
                    detail: "approval bridge lost before a receipt arrived".into(),
                })
            }
        };
        let audit_id = match &result {
            crate::protocol::DecisionResult::Confirmed { receipt } => receipt.audit_id.clone(),
            _ => None,
        };
        let outcome = verify_receipt(&self.hello.instance_id, request, decision.clone(), result)?;
        if !outcome.is_confirmed() {
            return Ok(outcome);
        }
        // A phone receipt is not enough on its own: the committed DSH audit must
        // name the same request and outcome before this Host claims success.
        let Some(audit_id) = audit_id.filter(|value| !value.is_empty()) else {
            return Ok(ExecutionOutcome::Unknown {
                detail: "approval receipt carried no audit identity".into(),
            });
        };
        match self
            .reconcile_approval_audit(request, decision, &audit_id)
            .await?
        {
            true => Ok(outcome),
            false => Ok(ExecutionOutcome::Unknown {
                detail: "DSH audit did not confirm this phone decision".into(),
            }),
        }
    }

    async fn answer_question(
        &self,
        request: &QuestionRequest,
        answer: QuestionAnswer,
    ) -> Result<ExecutionOutcome, AdapterError> {
        if !self.capabilities.contains(&OperationKind::AnswerQuestion) {
            return Err(AdapterError::Unsupported);
        }
        let Some((call_id, item_id)) = split_native_question_id(&request.native_id) else {
            return Ok(reject(
                RejectCode::StaleTarget,
                "question id is not recognized",
            ));
        };
        let expected_guard = question_guard(
            &self.hello.instance_id,
            &request.session.0,
            call_id,
            item_id,
            request.version,
        );
        if request.native_guard != expected_guard {
            return Ok(reject(
                RejectCode::StaleTarget,
                "question guard does not match the live projection",
            ));
        }
        if request.expires_at_unix_ms > 0 && now_unix_ms() >= request.expires_at_unix_ms {
            return Ok(reject(RejectCode::Expired, "question already expired"));
        }
        let projection = self.question_projection(&request.session).await?;
        let Some(pending) = pending_by_call_id(&projection, call_id) else {
            return Ok(reject(
                RejectCode::NotFound,
                "the question is no longer open",
            ));
        };
        let mut answers = Vec::new();
        for item in &pending.questions {
            if item.id == item_id {
                let offered: Vec<&str> = item
                    .options
                    .iter()
                    .map(|option| option.label.as_str())
                    .collect();
                let unknown: Vec<&String> = answer
                    .selected
                    .iter()
                    .filter(|selected| !offered.is_empty() && !offered.contains(&selected.as_str()))
                    .collect();
                if !unknown.is_empty() {
                    return Ok(reject(
                        RejectCode::InvalidRequest,
                        "selected option is not offered by this question",
                    ));
                }
                answers.push(crate::protocol::WireAnswerItemOut {
                    id: item.id.clone(),
                    selected: answer.selected.clone(),
                    custom: answer.free_text.clone(),
                });
            } else {
                // DSH's documented skip form keeps the batch complete without
                // claiming an answer for an item this command did not address.
                answers.push(crate::protocol::WireAnswerItemOut {
                    id: item.id.clone(),
                    selected: vec![],
                    custom: None,
                });
            }
        }
        let value = command_value!(
            self,
            "userQuestions/answer",
            json!({
                "agentId": request.session.0,
                "callId": call_id,
                "answer": {"answers": answers},
            })
        );
        let accepted = value.as_bool().unwrap_or(false);
        if !accepted {
            return Ok(reject(
                RejectCode::Conflict,
                "DSH did not accept this answer; another answer already won",
            ));
        }
        let deadline = tokio::time::Instant::now() + QUESTION_COMMIT_WAIT;
        loop {
            let projection = self.question_projection(&request.session).await?;
            if let Some(matches) = committed_question_result(
                &projection,
                call_id,
                item_id,
                &answer.selected,
                answer.free_text.as_deref(),
            ) {
                return if matches {
                    Ok(ExecutionOutcome::Confirmed(Receipt {
                        native_receipt: format!(
                            "question:{}",
                            digest_hex(&question_hash(
                                &self.hello.instance_id,
                                &request.session.0,
                                call_id,
                                item_id,
                                &answer,
                            ))
                        ),
                    }))
                } else {
                    // Our RPC was acknowledged but DSH recorded a different
                    // committed answer. Never attribute that result to us.
                    Ok(ExecutionOutcome::Unknown {
                        detail: "DSH committed a different question answer".into(),
                    })
                };
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(ExecutionOutcome::Unknown {
                    detail: "DSH accepted the answer but no committed result was observed".into(),
                });
            }
            tokio::time::sleep(QUESTION_COMMIT_POLL).await;
        }
    }
}

impl DshConnection {
    /// Read the committed audit pair for one approval. DSH appends
    /// `approval/decided` immediately after the waterfall settles, so this is a
    /// short bounded observation rather than a source of authority.
    async fn reconcile_approval_audit(
        &self,
        request: &ApprovalRequest,
        decision: Decision,
        audit_id: &str,
    ) -> Result<bool, AdapterError> {
        let expected = match decision {
            Decision::Approve => "allowed-once",
            Decision::Reject => "rejected",
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let value = self
                .call(
                    "session/events",
                    json!({
                        "request": {
                            "address": {"kind": "session", "sessionId": request.session.0},
                            "maxMessages": 50,
                        }
                    }),
                )
                .await?;
            let page: WireEventsPage = serde_json::from_value(value)
                .map_err(|_| AdapterError::Protocol("invalid events page".into()))?;
            for record in &page.records {
                let Some(event) = record.event.as_ref() else {
                    continue;
                };
                if event.kind != "approval/decided" {
                    continue;
                }
                if event.data.get("id").and_then(Value::as_str) != Some(audit_id) {
                    continue;
                }
                let outcome = event
                    .data
                    .get("outcome")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                return Ok(outcome == expected);
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn update_queue(
        &self,
        session: &NativeSessionId,
        item: &str,
        action: Value,
    ) -> Result<ExecutionOutcome, AdapterError> {
        let value = command_value!(
            self,
            "session/updateQueue",
            json!({
                "request": {
                    "sessionId": session.0,
                    "itemId": item,
                    "action": action,
                }
            })
        );
        let accepted = value
            .get("accepted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !accepted {
            return Ok(reject(
                RejectCode::Conflict,
                "queue mutation was not accepted",
            ));
        }
        Ok(ExecutionOutcome::Confirmed(Receipt {
            native_receipt: format!("queue:{item}"),
        }))
    }
}

/// Live preview stream over one `session/follow` opening with assistant frames.
pub struct PreviewStream {
    stream: crate::web::MuxStream,
}

impl PreviewStream {
    pub async fn next(&mut self) -> Option<Result<PreviewEvent, AdapterError>> {
        loop {
            match self.stream.next().await? {
                Ok(value) => {
                    if value.get("type").and_then(Value::as_str) == Some("assistant-stream") {
                        if let Some(frame) = value.get("frame") {
                            if let Some(preview) = preview_from_frame(frame) {
                                return Some(Ok(preview));
                            }
                        }
                        continue;
                    }
                    if value.get("type").and_then(Value::as_str) == Some("snapshot") {
                        if let Some(attempt) = value
                            .get("assistantStream")
                            .and_then(|baseline| baseline.get("activeAttempt"))
                        {
                            return Some(Ok(PreviewEvent::Start {
                                attempt: attempt
                                    .get("attemptId")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                turn: attempt.get("turn").and_then(Value::as_u64).unwrap_or(0)
                                    as u32,
                                step: attempt.get("step").and_then(Value::as_u64).unwrap_or(0)
                                    as u32,
                                started_after_seq: attempt
                                    .get("startedAfterSeq")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0),
                            }));
                        }
                        continue;
                    }
                }
                Err(error) => return Some(Err(web_error(error))),
            }
        }
    }
}

struct LiveWatch {
    tx: mpsc::Sender<SourceEvent>,
    session: String,
    home: PathBuf,
    registration: String,
    instance: String,
    live_revisions: std::collections::HashMap<String, i64>,
    projection: Projection,
}

/// Poll an approval subscription, or stay pending when it is gone. Keeping the
/// absent case pending means the owning `select!` never busy-loops on it.
async fn poll_approvals(
    slot: &mut Option<ApprovalSubscription>,
) -> Option<Result<SubscriptionPoll, ChannelError>> {
    match slot.as_mut() {
        Some(subscription) => Some(subscription.next_event().await),
        None => std::future::pending().await,
    }
}

/// Reopen the approval subscription for the exact incarnation this watch was
/// attached to. A bridge that restarted announces a new instance, so no stale
/// bridge can be picked up here.
async fn resubscribe_approvals(
    home: &Path,
    hub_id: &str,
    registration: &str,
    instance: &str,
) -> Option<ApprovalSubscription> {
    let announcement = list_announcements(home)
        .into_iter()
        .map(|(_, announcement)| announcement)
        .find(|announcement| {
            announcement.registration_id == registration && announcement.instance_id == instance
        })?;
    LocalChannel::connect(home, &announcement, hub_id)
        .await
        .ok()?
        .subscribe()
        .await
        .ok()
}

impl LiveWatch {
    /// True once the consumer dropped the watch stream.
    fn closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// Send one event. Returns false when the consumer is gone so every caller
    /// can leave its loop instead of reopening sockets forever.
    async fn emit(&mut self, event: SourceEvent) -> bool {
        if self.closed() {
            return false;
        }
        self.tx.send(event).await.is_ok()
    }

    /// Sleep, waking immediately when the consumer drops the watch stream.
    async fn idle(&mut self, duration: Duration) -> bool {
        tokio::select! {
            _ = self.tx.closed() => false,
            _ = tokio::time::sleep(duration) => !self.closed(),
        }
    }

    async fn handle_follow(&mut self, value: Value) -> bool {
        match value.get("type").and_then(Value::as_str) {
            Some("snapshot") => {
                let cursor = value.get("cursor").and_then(Value::as_i64).unwrap_or(0);
                let messages = self.messages_from_records(value.get("records"));
                if !messages.is_empty() {
                    return self
                        .emit(SourceEvent::HistoryBatch {
                            session: NativeSessionId(self.session.clone()),
                            from: None,
                            messages,
                            cursor: HistoryCursor(format!("seq:{cursor}")),
                        })
                        .await;
                }
            }
            Some("assistant/preview") => return self.handle_preview(&value).await,
            Some("start") | Some("chunk") | Some("end") => {
                return self.handle_native_live(&value).await
            }
            Some("event") => {
                let Some(event) = value.get("event") else {
                    return true;
                };
                if event.get("type").and_then(Value::as_str) == Some("assistant/preview") {
                    return self.handle_preview(event).await;
                }
                if let Ok(event) = serde_json::from_value::<WireSessionEvent>(event.clone()) {
                    let messages = self.projection.messages(&event);
                    if !messages.is_empty() {
                        return self
                            .emit(SourceEvent::HistoryBatch {
                                session: NativeSessionId(self.session.clone()),
                                from: None,
                                messages,
                                cursor: HistoryCursor(format!("seq:{}", event.seq)),
                            })
                            .await;
                    }
                }
            }
            Some("assistant-stream") => {
                if let Some(frame) = value.get("frame") {
                    return self.handle_native_live(frame).await;
                }
            }
            _ => {}
        }
        true
    }

    async fn handle_native_live(&mut self, frame: &Value) -> bool {
        let Some(attempt) = frame.get("attemptId").and_then(Value::as_str) else {
            return true;
        };
        let revision = frame.get("revision").and_then(Value::as_i64).unwrap_or(0);
        if self
            .live_revisions
            .get(attempt)
            .is_some_and(|previous| revision <= *previous)
        {
            return true;
        }
        self.live_revisions.insert(attempt.to_string(), revision);
        if let Some((attempt, update)) = crate::events::live_from_native_frame(frame) {
            return self
                .emit(SourceEvent::Live {
                    session: NativeSessionId(self.session.clone()),
                    attempt,
                    update,
                })
                .await;
        }
        true
    }

    async fn handle_preview(&mut self, value: &Value) -> bool {
        let Some(data) = value.get("data") else {
            return true;
        };
        let Some(attempt) = data.get("stream_id").and_then(Value::as_str) else {
            return true;
        };
        let revision = data.get("revision").and_then(Value::as_i64).unwrap_or(0);
        if self
            .live_revisions
            .get(attempt)
            .is_some_and(|previous| revision <= *previous)
        {
            return true;
        }
        self.live_revisions.insert(attempt.to_string(), revision);
        if let Some(update) = crate::events::live_from_preview(data) {
            return self
                .emit(SourceEvent::Live {
                    session: NativeSessionId(self.session.clone()),
                    attempt: attempt.to_string(),
                    update,
                })
                .await;
        }
        true
    }

    fn messages_from_records(&mut self, records: Option<&Value>) -> Vec<HistoryMessage> {
        let Some(records) = records.and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut messages = Vec::new();
        for record in records {
            let Some(event) = record.get("event") else {
                continue;
            };
            let Ok(event) = serde_json::from_value::<WireSessionEvent>(event.clone()) else {
                continue;
            };
            messages.extend(self.projection.messages(&event));
        }
        messages
    }

    async fn handle_approval(&mut self, event: crate::protocol::ChannelEvent) -> bool {
        match event {
            crate::protocol::ChannelEvent::ApprovalRequested { request } => {
                if request.session_id == self.session {
                    return self
                        .emit(SourceEvent::ApprovalRequested(approval_from_notice(
                            request,
                        )))
                        .await;
                }
                true
            }
            crate::protocol::ChannelEvent::ApprovalResolved { native_id } => {
                self.emit(SourceEvent::ApprovalResolved { native_id }).await
            }
        }
    }

    async fn gap(&mut self, reason: String) -> bool {
        let scope = format!(
            "{}:{}:{}",
            self.registration,
            self.instance,
            redact_path(&self.home, &self.home.join(crate::paths::BRIDGE_DIR))
        );
        self.emit(SourceEvent::Gap { scope, reason }).await
    }
}

fn summary_from_row(identity: &InstanceIdentity, row: WireSessionSummary) -> SessionSummary {
    let title = row
        .projections
        .as_ref()
        .and_then(|hints: &WireProjectionHints| hints.values.get("title"))
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| row.session_id.clone());
    SessionSummary {
        native_id: NativeSessionId(row.session_id),
        title,
        cwd: row.cwd,
        updated_at_unix_ms: row.updated_at,
        scope: ScopeProof {
            store_id: Some(identity.registration.clone()),
            proved_membership: true,
            evidence: "session/list".into(),
        },
        verified_target: true,
    }
}

fn approval_from_notice(notice: ApprovalNotice) -> ApprovalRequest {
    ApprovalRequest {
        native_id: notice.native_id,
        session: NativeSessionId(notice.session_id),
        turn: notice.turn.map(NativeTurnId),
        tool_name: notice.tool_name,
        call_id: notice.call_id,
        reason: notice.reason,
        version: notice.version,
        expires_at_unix_ms: notice.expires_at_unix_ms,
        native_guard: notice.native_guard,
    }
}

fn queue_entries(items: Vec<crate::protocol::WireQueuedItem>) -> Vec<QueueEntry> {
    items
        .into_iter()
        .enumerate()
        .map(|(position, item)| {
            let placement = match item.placement.as_str() {
                "queued" => whalerein_hub::QueuePlacement::Queued,
                "steering" => whalerein_hub::QueuePlacement::Steering,
                "context" => whalerein_hub::QueuePlacement::Context,
                _ => whalerein_hub::QueuePlacement::Unspecified,
            };
            let editable = item.rpc_id.as_deref().is_some_and(|id| !id.is_empty())
                && matches!(
                    placement,
                    whalerein_hub::QueuePlacement::Queued | whalerein_hub::QueuePlacement::Steering
                );
            let mut blocks = if editable {
                crate::events::content_blocks(&Value::Array(item.content))
            } else {
                vec![whalerein_hub::HistoryBlock::Notice(
                    whalerein_hub::NoticeContent {
                        category: whalerein_hub::NoticeCategory::Omission,
                        state: whalerein_hub::NoticeState::Completed,
                        summary: Some("Content is unavailable in this projection".into()),
                    },
                )]
            };
            if blocks.is_empty() && !editable {
                blocks.push(whalerein_hub::HistoryBlock::Notice(
                    whalerein_hub::NoticeContent {
                        category: whalerein_hub::NoticeCategory::Omission,
                        state: whalerein_hub::NoticeState::Completed,
                        summary: Some("Content is unavailable in this projection".into()),
                    },
                ));
            }
            QueueEntry {
                native_id: item.id,
                position: position as u32,
                text: if editable {
                    blocks
                        .iter()
                        .filter_map(|block| match block {
                            whalerein_hub::HistoryBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>()
                } else {
                    String::new()
                },
                placement,
                actions: if editable {
                    vec![
                        whalerein_hub::QueueAction::Edit,
                        whalerein_hub::QueueAction::Remove,
                        whalerein_hub::QueueAction::Promote,
                    ]
                } else {
                    Vec::new()
                },
                blocks,
            }
        })
        .collect()
}

fn verify_receipt(
    instance: &str,
    request: &ApprovalRequest,
    decision: Decision,
    result: crate::protocol::DecisionResult,
) -> Result<ExecutionOutcome, AdapterError> {
    use crate::protocol::DecisionResult;
    let receipt = match &result {
        DecisionResult::Confirmed { receipt }
        | DecisionResult::AlreadyResolved { receipt }
        | DecisionResult::Expired { receipt }
        | DecisionResult::GuardChanged { receipt } => Some(receipt.clone()),
        DecisionResult::Unknown { .. } => None,
    };
    if let Some(receipt) = receipt {
        let expected_decision = DecisionWire::from(decision);
        if receipt.native_id != request.native_id
            || receipt.request_version != request.version
            || receipt.request_guard != request.native_guard
            || receipt.decision != expected_decision
            || receipt.plugin_instance != instance
            || receipt.receipt_id.is_empty()
            || receipt.audit_id.as_deref().is_none_or(str::is_empty)
            || receipt.settled_at_unix_ms <= 0
        {
            return Ok(ExecutionOutcome::Unknown {
                detail: "approval receipt did not match the exact request".into(),
            });
        }
        if receipt.settled_at_unix_ms > now_unix_ms() + 60_000 {
            return Ok(ExecutionOutcome::Unknown {
                detail: "approval receipt carried an implausible settlement time".into(),
            });
        }
    }
    Ok(decision_outcome(result))
}

fn parse_read_cursor(cursor: Option<&HistoryCursor>) -> Result<Option<(i64, i64)>, AdapterError> {
    // The transport's watch baseline uses this sentinel for "from the
    // beginning"; it is not a native DSH sequence cursor.
    cursor
        .filter(|cursor| !matches!(cursor.0.as_str(), "history-start" | "history-end"))
        .map(|cursor| parse_history_cursor(&cursor.0))
        .transpose()
}

fn parse_history_cursor(cursor: &str) -> Result<(i64, i64), AdapterError> {
    let mut parts = cursor.split(':');
    let version = parts.next();
    let cut = parts.next().and_then(|value| value.parse::<i64>().ok());
    let before = parts.next().and_then(|value| value.parse::<i64>().ok());
    match (version, cut, before, parts.next()) {
        (Some("v1"), Some(cut), Some(before), None) if cut >= 0 && before >= 0 => Ok((cut, before)),
        _ => Err(AdapterError::Protocol("invalid history cursor".into())),
    }
}

fn question_hash(
    instance: &str,
    session: &str,
    call_id: &str,
    item_id: &str,
    answer: &QuestionAnswer,
) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(
        format!(
            "whalerein-hub/dsh-question-answer/v1|{instance}|{session}|{call_id}|{item_id}|{}|{}",
            answer.selected.join("\u{1f}"),
            answer.free_text.as_deref().unwrap_or("")
        )
        .as_bytes(),
    );
    hasher.finalize().into()
}

fn text_is_empty(text: &str) -> bool {
    text.trim().is_empty()
}

fn rpc_reject_code(code: &str) -> RejectCode {
    match code {
        "session/not-found" | "subagent/not-found" => RejectCode::NotFound,
        "session/queue-item-not-found" => RejectCode::NotFound,
        "session/steer-unavailable" => RejectCode::Conflict,
        "session/conflict" | "agent-preset/conflict" => RejectCode::Conflict,
        "session/agent-busy" | "session/writer-held" => RejectCode::Busy,
        "session/wait-timeout" => RejectCode::Expired,
        "session/model-unavailable" | "session/provider-models-unavailable" => {
            RejectCode::InvalidRequest
        }
        "session/migration-required" => RejectCode::Unsupported,
        "gateway/method-unavailable" | "gateway/definition-unavailable" => RejectCode::Unsupported,
        "gateway/input-invalid" | "gateway/arguments-invalid" => RejectCode::InvalidRequest,
        "remote-access/denied" => RejectCode::ScopeDenied,
        "gateway/peer-disposed" => RejectCode::Expired,
        "userQuestions/reply-queued" => RejectCode::Conflict,
        _ => RejectCode::Internal,
    }
}

fn channel_error(error: ChannelError) -> AdapterError {
    match error {
        ChannelError::ProtocolMismatch => AdapterError::Protocol("bridge protocol mismatch".into()),
        ChannelError::Rejected(detail) => AdapterError::AttachmentRejected(detail),
        ChannelError::Unauthorized => {
            AdapterError::AttachmentRejected("bridge denied the enrolled Hub".into())
        }
        ChannelError::Unavailable | ChannelError::Transport => {
            AdapterError::Transport("bridge channel is unavailable".into())
        }
        ChannelError::InvalidFrame => {
            AdapterError::Protocol("bridge channel sent an invalid frame".into())
        }
    }
}

fn web_error(error: WebError) -> AdapterError {
    match error {
        WebError::Unauthorized => {
            AdapterError::Transport("DSH Web peer rejected the launch credential".into())
        }
        WebError::Transport => AdapterError::Transport("DSH Web peer is unreachable".into()),
        WebError::Handshake(detail) => AdapterError::AttachmentRejected(detail),
        WebError::Protocol(detail) => AdapterError::Protocol(detail),
        WebError::Rpc {
            code,
            message,
            endpoint,
        } => AdapterError::Protocol(format!("{endpoint} failed: {code}: {message}")),
        WebError::Stream(detail) => AdapterError::Transport(format!("stream failed: {detail}")),
    }
}

pub(crate) fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Public approval digest used by the Host's device-facing projection. Kept here
/// so the adapter can be tested against the same vectors without exposing a
/// native guard publicly.
pub fn public_approval_digest(
    request: &ApprovalRequest,
    public_approval: &str,
    public_session: &str,
) -> String {
    digest_hex(&approval_digest_v2(
        public_approval,
        public_session,
        &request.tool_name,
        &request.call_id,
        &request.reason,
        "",
        "",
        "",
        "",
        request.version,
        request.expires_at_unix_ms,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approval() -> ApprovalRequest {
        ApprovalRequest {
            native_id: "n".into(),
            session: NativeSessionId("s".into()),
            turn: None,
            tool_name: "bash".into(),
            call_id: "c".into(),
            reason: "r".into(),
            version: 1,
            expires_at_unix_ms: now_unix_ms() + 60_000,
            native_guard: "g".into(),
        }
    }

    #[test]
    fn history_cursors_are_strict_and_bounded() {
        assert_eq!(parse_history_cursor("v1:10:5").unwrap(), (10, 5));
        assert!(parse_history_cursor("v1:10").is_err());
        assert!(parse_history_cursor("v2:10:5").is_err());
        assert!(parse_history_cursor("v1:-1:5").is_err());
    }

    #[test]
    fn receipt_must_match_every_bound_field() {
        let request = approval();
        let mut receipt = crate::protocol::ApprovalReceipt {
            native_id: "n".into(),
            decision: DecisionWire::Approve,
            winner: "phone".into(),
            settled_at_unix_ms: now_unix_ms(),
            request_version: 1,
            request_guard: "g".into(),
            plugin_instance: "i".into(),
            audit_id: Some("a1".into()),
            receipt_id: "r1".into(),
        };
        let ok = verify_receipt(
            "i",
            &request,
            Decision::Approve,
            crate::protocol::DecisionResult::Confirmed {
                receipt: receipt.clone(),
            },
        )
        .unwrap();
        assert!(ok.is_confirmed());

        receipt.request_guard = "other".into();
        let bad = verify_receipt(
            "i",
            &request,
            Decision::Approve,
            crate::protocol::DecisionResult::Confirmed { receipt },
        )
        .unwrap();
        assert!(bad.is_unknown());
    }

    #[test]
    fn attachment_open_payload_carries_intrinsic_metadata() {
        let image = whalerein_hub::NativeAttachmentRef {
            attachment_id: "sha256:abc".into(),
            media_type: "image/png".into(),
            width: Some(640),
            height: Some(480),
            bytes: Some(2048),
            name: Some("shot.png".into()),
        };
        let payload: Value =
            serde_json::from_str(&attachment_open_payload(&image)).expect("image payload");
        assert_eq!(payload["attachmentId"], "sha256:abc");
        assert_eq!(payload["mediaType"], "image/png");
        assert_eq!(payload["width"], 640);
        assert_eq!(payload["height"], 480);
        assert_eq!(payload["bytes"], 2048);
        assert_eq!(payload["name"], "shot.png");

        let file = whalerein_hub::NativeAttachmentRef {
            attachment_id: "sha256:def".into(),
            media_type: "text/plain".into(),
            width: None,
            height: None,
            bytes: Some(5),
            name: Some("note.txt".into()),
        };
        let payload: Value =
            serde_json::from_str(&attachment_open_payload(&file)).expect("file payload");
        assert_eq!(payload["attachmentId"], "sha256:def");
        assert_eq!(payload["mediaType"], "text/plain");
        assert_eq!(payload["bytes"], 5);
        assert_eq!(payload["name"], "note.txt");
        assert!(payload.get("width").is_none());
        assert!(payload.get("height").is_none());
    }

    #[test]
    fn queue_skips_context_entries_and_joins_text() {
        let entries = queue_entries(vec![
            crate::protocol::WireQueuedItem {
                id: "1".into(),
                placement: "queued".into(),
                rpc_id: Some("rpc-1".into()),
                content: vec![
                    json!({"type": "text", "text": "a"}),
                    json!({"type": "text", "text": "b"}),
                    json!({"type": "image", "attachment": {
                        "attachmentId": "sha256:x", "mediaType": "image/png",
                        "bytes": 3, "name": "q.png"
                    }}),
                ],
            },
            crate::protocol::WireQueuedItem {
                id: "2".into(),
                placement: "context".into(),
                rpc_id: None,
                content: vec![json!({"type": "text", "text": "hidden"})],
            },
        ]);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].text, "ab");
        assert_eq!(entries[0].placement, whalerein_hub::QueuePlacement::Queued);
        assert_eq!(entries[0].actions.len(), 3);
        assert!(matches!(
            &entries[0].blocks[2],
            whalerein_hub::HistoryBlock::Attachment(attachment)
                if attachment.name == "q.png" && attachment.available
        ));
        assert_eq!(entries[1].placement, whalerein_hub::QueuePlacement::Context);
        assert!(entries[1].actions.is_empty());
        assert!(matches!(
            &entries[1].blocks[0],
            whalerein_hub::HistoryBlock::Notice(_)
        ));
    }

    #[test]
    fn rpc_codes_map_to_the_host_vocabulary() {
        for (code, expected) in [
            ("session/not-found", RejectCode::NotFound),
            ("subagent/not-found", RejectCode::NotFound),
            ("session/queue-item-not-found", RejectCode::NotFound),
            ("session/steer-unavailable", RejectCode::Conflict),
            ("session/conflict", RejectCode::Conflict),
            ("agent-preset/conflict", RejectCode::Conflict),
            ("session/agent-busy", RejectCode::Busy),
            ("session/writer-held", RejectCode::Busy),
            ("session/wait-timeout", RejectCode::Expired),
            ("session/model-unavailable", RejectCode::InvalidRequest),
            (
                "session/provider-models-unavailable",
                RejectCode::InvalidRequest,
            ),
            ("session/migration-required", RejectCode::Unsupported),
            ("gateway/method-unavailable", RejectCode::Unsupported),
            ("gateway/definition-unavailable", RejectCode::Unsupported),
            ("gateway/input-invalid", RejectCode::InvalidRequest),
            ("gateway/arguments-invalid", RejectCode::InvalidRequest),
            ("remote-access/denied", RejectCode::ScopeDenied),
            ("gateway/peer-disposed", RejectCode::Expired),
            ("userQuestions/reply-queued", RejectCode::Conflict),
            ("something/else", RejectCode::Internal),
        ] {
            assert_eq!(rpc_reject_code(code), expected, "{code}");
        }
    }

    #[test]
    fn channel_and_web_errors_keep_their_categories() {
        assert!(matches!(
            channel_error(ChannelError::ProtocolMismatch),
            AdapterError::Protocol(_)
        ));
        assert!(matches!(
            channel_error(ChannelError::Rejected("x".into())),
            AdapterError::AttachmentRejected(_)
        ));
        assert!(matches!(
            channel_error(ChannelError::Unauthorized),
            AdapterError::AttachmentRejected(_)
        ));
        assert!(matches!(
            channel_error(ChannelError::Unavailable),
            AdapterError::Transport(_)
        ));
        assert!(matches!(
            channel_error(ChannelError::Transport),
            AdapterError::Transport(_)
        ));
        assert!(matches!(
            channel_error(ChannelError::InvalidFrame),
            AdapterError::Protocol(_)
        ));

        assert!(matches!(
            web_error(WebError::Unauthorized),
            AdapterError::Transport(_)
        ));
        assert!(matches!(
            web_error(WebError::Transport),
            AdapterError::Transport(_)
        ));
        assert!(matches!(
            web_error(WebError::Handshake("x".into())),
            AdapterError::AttachmentRejected(_)
        ));
        assert!(matches!(
            web_error(WebError::Protocol("x".into())),
            AdapterError::Protocol(_)
        ));
        match web_error(WebError::Rpc {
            code: "c".into(),
            message: "m".into(),
            endpoint: "e".into(),
        }) {
            AdapterError::Protocol(detail) => {
                assert!(detail.contains("e failed: c: m"));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            web_error(WebError::Stream("x".into())),
            AdapterError::Transport(_)
        ));
    }

    #[test]
    fn session_rows_fall_back_to_the_native_id_for_a_title() {
        let identity = InstanceIdentity {
            product_key: "dsh".into(),
            registration: "reg".into(),
            incarnation: "inst".into(),
            label: "DSH".into(),
            store: whalerein_hub::StoreKind::Isolated,
        };
        let titled = summary_from_row(
            &identity,
            crate::protocol::WireSessionSummary {
                session_id: "s1".into(),
                updated_at: 7,
                cwd: Some("/w".into()),
                blank: false,
                running: false,
                parent_session_id: None,
                origin: None,
                projections: Some(crate::protocol::WireProjectionHints {
                    values: json!({"title": "Title"}),
                }),
            },
        );
        assert_eq!(titled.title, "Title");
        assert_eq!(titled.updated_at_unix_ms, 7);
        assert_eq!(titled.scope.store_id.as_deref(), Some("reg"));

        for projections in [
            Some(crate::protocol::WireProjectionHints {
                values: json!({"title": ""}),
            }),
            Some(crate::protocol::WireProjectionHints { values: json!({}) }),
            None,
        ] {
            let row = summary_from_row(
                &identity,
                crate::protocol::WireSessionSummary {
                    session_id: "s1".into(),
                    updated_at: 0,
                    cwd: None,
                    blank: false,
                    running: false,
                    parent_session_id: None,
                    origin: None,
                    projections,
                },
            );
            assert_eq!(row.title, "s1");
        }
    }

    #[test]
    fn approval_notices_keep_the_native_turn() {
        let request = approval_from_notice(ApprovalNotice {
            native_id: "n".into(),
            session_id: "s".into(),
            turn: Some("3".into()),
            tool_name: "bash".into(),
            call_id: "c".into(),
            reason: "r".into(),
            version: 2,
            expires_at_unix_ms: 9,
            native_guard: "g".into(),
        });
        assert_eq!(request.turn, Some(NativeTurnId("3".into())));
        assert_eq!(request.session, NativeSessionId("s".into()));
    }

    #[test]
    fn history_cursor_requires_exactly_three_numeric_parts() {
        assert!(parse_history_cursor("v1:x:5").is_err());
        assert!(parse_history_cursor("v1:10:y").is_err());
        assert!(parse_history_cursor("v1:10:5:9").is_err());
    }

    fn receipt_for(request: &ApprovalRequest) -> crate::protocol::ApprovalReceipt {
        crate::protocol::ApprovalReceipt {
            native_id: request.native_id.clone(),
            decision: DecisionWire::Approve,
            winner: "phone".into(),
            settled_at_unix_ms: now_unix_ms(),
            request_version: request.version,
            request_guard: request.native_guard.clone(),
            plugin_instance: "i".into(),
            audit_id: Some("a1".into()),
            receipt_id: "r1".into(),
        }
    }

    #[test]
    fn receipt_validation_rejects_every_mismatched_binding() {
        let request = approval();
        let base = receipt_for(&request);
        let cases: Vec<crate::protocol::ApprovalReceipt> = vec![
            {
                let mut receipt = base.clone();
                receipt.native_id = "other".into();
                receipt
            },
            {
                let mut receipt = base.clone();
                receipt.request_version = 2;
                receipt
            },
            {
                let mut receipt = base.clone();
                receipt.request_guard = "other".into();
                receipt
            },
            {
                let mut receipt = base.clone();
                receipt.decision = DecisionWire::Reject;
                receipt
            },
            {
                let mut receipt = base.clone();
                receipt.plugin_instance = "other".into();
                receipt
            },
            {
                let mut receipt = base.clone();
                receipt.receipt_id.clear();
                receipt
            },
            {
                let mut receipt = base.clone();
                receipt.audit_id = None;
                receipt
            },
            {
                let mut receipt = base.clone();
                receipt.audit_id = Some(String::new());
                receipt
            },
            {
                let mut receipt = base.clone();
                receipt.settled_at_unix_ms = 0;
                receipt
            },
            {
                let mut receipt = base.clone();
                receipt.settled_at_unix_ms = now_unix_ms() + 120_000;
                receipt
            },
        ];
        for receipt in cases {
            let outcome = verify_receipt(
                "i",
                &request,
                Decision::Approve,
                crate::protocol::DecisionResult::Confirmed { receipt },
            )
            .unwrap();
            assert!(outcome.is_unknown());
        }

        let unknown = verify_receipt(
            "i",
            &request,
            Decision::Approve,
            crate::protocol::DecisionResult::Unknown {
                detail: "lost".into(),
            },
        )
        .unwrap();
        assert!(unknown.is_unknown());

        let expired = verify_receipt(
            "i",
            &request,
            Decision::Approve,
            crate::protocol::DecisionResult::AlreadyResolved {
                receipt: crate::protocol::ApprovalReceipt {
                    winner: "expired".into(),
                    ..base.clone()
                },
            },
        )
        .unwrap();
        assert_eq!(
            expired,
            ExecutionOutcome::Rejected {
                code: RejectCode::Expired,
                detail: "approval was already settled by expired".into()
            }
        );

        for result in [
            crate::protocol::DecisionResult::Expired {
                receipt: base.clone(),
            },
            crate::protocol::DecisionResult::GuardChanged {
                receipt: base.clone(),
            },
        ] {
            let outcome = verify_receipt("i", &request, Decision::Approve, result).unwrap();
            assert!(matches!(outcome, ExecutionOutcome::Rejected { .. }));
        }
    }

    #[test]
    fn public_approval_digests_are_stable_and_bound() {
        let request = approval();
        let one = public_approval_digest(&request, "approval", "session");
        assert_eq!(one.len(), 64);
        assert_eq!(one, public_approval_digest(&request, "approval", "session"));
        assert_ne!(one, public_approval_digest(&request, "approval", "other"));
    }

    #[test]
    fn text_emptiness_ignores_whitespace() {
        assert!(text_is_empty(" \n\t"));
        assert!(!text_is_empty("x"));
    }

    fn watch_fixture() -> (LiveWatch, mpsc::Receiver<SourceEvent>) {
        let (tx, rx) = mpsc::channel(8);
        (
            LiveWatch {
                tx,
                session: "s".into(),
                home: PathBuf::from("/home/.dsh"),
                registration: "reg".into(),
                instance: "inst".into(),
                live_revisions: std::collections::HashMap::new(),
                projection: Projection::default(),
            },
            rx,
        )
    }

    #[tokio::test]
    async fn live_watch_projects_snapshots_and_events() {
        let (mut watch, mut rx) = watch_fixture();
        watch
            .handle_follow(json!({
                "type": "snapshot",
                "cursor": 6,
                "records": [{"event": {
                    "type": "user/message",
                    "seq": 1,
                    "time": 1,
                    "data": {"id": "m1", "source": {"kind": "user"}, "content": [{"type": "text", "text": "hi"}]},
                }}],
            }))
            .await;
        match rx.recv().await.unwrap() {
            SourceEvent::HistoryBatch {
                messages, cursor, ..
            } => {
                assert_eq!(messages.len(), 1);
                assert_eq!(cursor.0, "seq:6");
            }
            other => panic!("unexpected {other:?}"),
        }

        watch
            .handle_follow(json!({
                "type": "event",
                "event": {
                    "type": "assistant/message",
                    "seq": 7,
                    "time": 7,
                    "data": {"message": {"id": "m2", "content": [{"type": "text", "text": "reply"}]}},
                },
            }))
            .await;
        match rx.recv().await.unwrap() {
            SourceEvent::HistoryBatch {
                messages, cursor, ..
            } => {
                assert_eq!(messages[0].message_id, "m2");
                assert_eq!(cursor.0, "seq:7");
            }
            other => panic!("unexpected {other:?}"),
        }

        watch.handle_follow(json!({"type": "unknown"})).await;
        watch
            .handle_follow(json!({"type": "snapshot", "records": []}))
            .await;
        watch
            .handle_follow(json!({"type": "event", "event": {"type": "noise"}}))
            .await;
        watch
            .handle_follow(json!({"type": "event", "event": {"type": "user/message"}}))
            .await;
        assert!(tokio::time::timeout(Duration::from_millis(50), rx.recv())
            .await
            .is_err());
    }

    #[test]
    fn live_watch_ignores_malformed_record_collections() {
        let (mut watch, _rx) = watch_fixture();
        assert!(watch.messages_from_records(None).is_empty());
        assert!(watch.messages_from_records(Some(&json!("nope"))).is_empty());
        assert!(watch
            .messages_from_records(Some(&json!([{"no_event": true}])))
            .is_empty());
        assert!(watch
            .messages_from_records(Some(&json!([{"event": {"type": "noise"}}])))
            .is_empty());
    }

    #[tokio::test]
    async fn live_watch_projects_matching_approvals_and_gaps() {
        let (mut watch, mut rx) = watch_fixture();
        let notice = ApprovalNotice {
            native_id: "n".into(),
            session_id: "s".into(),
            turn: None,
            tool_name: "bash".into(),
            call_id: "c".into(),
            reason: "r".into(),
            version: 1,
            expires_at_unix_ms: 1,
            native_guard: "g".into(),
        };
        watch
            .handle_approval(crate::protocol::ChannelEvent::ApprovalRequested {
                request: notice.clone(),
            })
            .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            SourceEvent::ApprovalRequested(request) if request.native_id == "n"
        ));

        watch
            .handle_approval(crate::protocol::ChannelEvent::ApprovalRequested {
                request: ApprovalNotice {
                    session_id: "other".into(),
                    ..notice
                },
            })
            .await;
        assert!(tokio::time::timeout(Duration::from_millis(50), rx.recv())
            .await
            .is_err());

        watch
            .handle_approval(crate::protocol::ChannelEvent::ApprovalResolved {
                native_id: "n".into(),
            })
            .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            SourceEvent::ApprovalResolved { native_id } if native_id == "n"
        ));

        watch.gap("closed".into()).await;
        match rx.recv().await.unwrap() {
            SourceEvent::Gap { scope, reason } => {
                assert!(scope.contains("reg:inst"));
                assert!(scope.contains("$DSH_HOME"));
                assert_eq!(reason, "closed");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn watch_history_start_is_not_a_native_cursor() {
        assert_eq!(
            parse_read_cursor(Some(&HistoryCursor("history-start".into()))).unwrap(),
            None
        );
        assert_eq!(
            parse_read_cursor(Some(&HistoryCursor("history-end".into()))).unwrap(),
            None
        );
        assert_eq!(
            parse_read_cursor(Some(&HistoryCursor("v1:9:4".into()))).unwrap(),
            Some((9, 4))
        );
    }
}
