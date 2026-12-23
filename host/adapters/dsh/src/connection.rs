//! Map Hub operations onto a single initialized DSH App Server connection.

mod history;
mod message_reply;
mod question_content;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc};
use whalerein_hub::{
    AdapterError, AgentConnection, ApprovalRequest, CapabilitySet, Completeness, CreateRequest,
    CreatedSession, Decision, DeliveryMode, ExecutionOutcome, HistoryCursor, HistoryPage,
    InstanceIdentity, Interests, MessageReplyEvidence, ModelCatalog, ModelGroup, ModelOption,
    NativeAttachmentRef, NativeCommand, NativeSessionId, NativeTurnId, QuestionAnswer,
    QuestionOption, QuestionRequest, QueueEntry, QueueSnapshot, Receipt, RejectCode, RuntimeState,
    ScopeProof, SessionPage, SessionSummary, SourceAttachment, SourceAttachmentChunk, SourceEvent,
    TurnInput, WaitInput, WaitObservation, WaitReason, WaitState, WatchStream,
};

use whalerein_hub::question::{
    BatchAnswerItem, NativeQuestionBatch, NativeQuestionInventory, NativeQuestionPhase,
    QuestionInventoryStamp,
};

use crate::discovery::Instance;
use crate::events::{
    live_from_native_baseline, live_from_native_frame, queue_content_blocks, Projection,
};
use crate::protocol::{
    ApprovalItem, Initialize, Notification, QuestionItem, WireModelCatalog, WireModelSelection,
    WireQueuedItem, WireSessionEvent, WireSessionList, WireSessionState, WireSessionSummary,
    WireWaitResult, WireWaitState,
};
use crate::transport::{RpcFailure, Transport};

type QueueUpdateLock = tokio::sync::Mutex<()>;

pub struct DshConnection {
    identity: InstanceIdentity,
    capabilities: CapabilitySet,
    hello: Initialize,
    rpc: Arc<Transport>,
    attachments: Mutex<HashMap<String, Attachment>>,
    queue_updates: Mutex<HashMap<String, Weak<QueueUpdateLock>>>,
}

/// Dropping a Host command at its deadline must release the native claim
/// even when its normal cancellation branch can no longer be polled.
struct OpenAnswerRpc {
    transport: Arc<Transport>,
    abort: Option<Value>,
}

impl OpenAnswerRpc {
    async fn cancel(&mut self) {
        if let Some(params) = self.abort.take() {
            Self::abort_on(&self.transport, params).await;
        }
    }

    async fn abort_on(transport: &Transport, params: Value) {
        let _ = tokio::time::timeout(
            Duration::from_millis(250),
            transport.request("question.abort_answer", params),
        )
        .await;
    }
}

impl Drop for OpenAnswerRpc {
    fn drop(&mut self) {
        if let (Some(params), Ok(runtime)) =
            (self.abort.take(), tokio::runtime::Handle::try_current())
        {
            let transport = Arc::clone(&self.transport);
            runtime.spawn(async move { Self::abort_on(&transport, params).await });
        }
    }
}

impl Drop for DshConnection {
    fn drop(&mut self) {
        self.rpc.close();
    }
}

#[derive(Clone, Copy)]
struct Attachment {
    size: u64,
    deadline: u64,
    max_chunk: u32,
}

#[derive(Deserialize)]
struct OpenAttachment {
    handle: String,
    media_type: String,
    name: String,
    size: u64,
    max_chunk_bytes: u32,
    expires_at_unix_ms: u64,
}

#[derive(Deserialize)]
struct AttachmentChunk {
    offset: u64,
    length: usize,
    data_base64: String,
    #[serde(rename = "final")]
    final_chunk: bool,
    total_size: Option<u64>,
    sha256_hex: Option<String>,
}

#[derive(Deserialize)]
struct Queue {
    items: Vec<WireQueuedItem>,
    version: String,
}

#[derive(Deserialize)]
struct QuestionList {
    stamp: Option<QuestionInventoryStamp>,
    availability: String,
    items: Vec<QuestionItem>,
}

#[derive(Deserialize)]
struct WaitStateReply {
    state: WireWaitState,
}

impl DshConnection {
    pub(crate) fn new(
        identity: InstanceIdentity,
        capabilities: CapabilitySet,
        instance: Instance,
    ) -> Self {
        Self {
            identity,
            capabilities,
            hello: instance.hello,
            rpc: instance.rpc,
            attachments: Mutex::new(HashMap::new()),
            queue_updates: Mutex::default(),
        }
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcFailure> {
        if crate::bulk::supports(&self.hello, method) {
            crate::bulk::request(&self.rpc, method, params).await
        } else {
            self.rpc.request(method, params).await
        }
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<T, AdapterError> {
        if !self.hello.supports(method) {
            return Err(AdapterError::Unsupported);
        }
        decode(method, self.request(method, params).await?)
    }

    fn fenced(&self, mut params: Value) -> Value {
        params["expected_incarnation_id"] = json!(self.identity.incarnation);
        params
    }

    async fn mutate(&self, method: &str, params: Value) -> Result<Value, ExecutionOutcome> {
        if !self.hello.supports(method) {
            return Err(reject(RejectCode::Unsupported, "DSH lacks this capability"));
        }
        self.request(method, self.fenced(params))
            .await
            .map_err(|error| command_error(method, error))
    }

    async fn session_state(
        &self,
        session: &NativeSessionId,
    ) -> Result<WireSessionState, AdapterError> {
        let result: Value = self
            .call("session.state", session_filter(Some(session)))
            .await?;
        decode("session.state", result["state"].clone())
    }

    async fn question_items(
        &self,
        session: Option<&NativeSessionId>,
    ) -> Result<Vec<QuestionItem>, AdapterError> {
        if !self.hello.supports("question.list") {
            return Ok(Vec::new());
        }
        Ok(self.question_inventory(session, false).await?.items)
    }

    async fn question_inventory(
        &self,
        session: Option<&NativeSessionId>,
        normalize_admission: bool,
    ) -> Result<QuestionList, AdapterError> {
        let mut params = session_filter(session);
        if normalize_admission {
            params["normalize_admission"] = json!(true);
            if self.hello.supports("question.content") {
                params["defer_content"] = json!(true);
            }
        }
        let response: QuestionList = self.call("question.list", params).await?;
        match response.availability.as_str() {
            "available" => Ok(response),
            "unsupported" => Err(AdapterError::Unsupported),
            _ => Err(AdapterError::Transport(
                "DSH question inventory is unavailable".into(),
            )),
        }
    }

    async fn project_wait_state(
        &self,
        session: &NativeSessionId,
        state: WireWaitState,
    ) -> Result<WaitState, AdapterError> {
        let mut pending_input = Vec::new();
        for input in state.pending_input {
            let kind = match input.as_str() {
                "approval" => WaitInput::Approval,
                "question" => WaitInput::Question,
                _ => WaitInput::Other,
            };
            if !pending_input.contains(&kind) {
                pending_input.push(kind);
            }
        }
        // The App Server can own a pending approval or an open question
        // without that input being visible in the native local wait state.
        if state.running {
            for kind in self.broker_pending_input(session).await? {
                if !pending_input.contains(&kind) {
                    pending_input.push(kind);
                }
            }
        }
        Ok(WaitState {
            active: state.active,
            running: state.running,
            queue_available: state.queue.is_some(),
            pending_input,
        })
    }

    /// App Server-owned input that the native local wait state does not report:
    /// a pending remote approval or an open question for this session.
    async fn broker_pending_input(
        &self,
        session: &NativeSessionId,
    ) -> Result<Vec<WaitInput>, AdapterError> {
        let (approvals, questions) = tokio::try_join!(
            self.approvals(Some(session)),
            self.question_items(Some(session)),
        )?;
        let mut pending = Vec::new();
        if approvals
            .iter()
            .any(|approval| &approval.session == session)
        {
            pending.push(WaitInput::Approval);
        }
        if questions
            .iter()
            .any(|question| question.session_id == session.0 && question.state == "open")
        {
            pending.push(WaitInput::Question);
        }
        Ok(pending)
    }

    /// Evidenced pending input for a session: the source's native wait-state
    /// kinds plus input owned by the App Server broker.
    async fn pending_input(&self, session: &NativeSessionId) -> Vec<WaitInput> {
        if self.hello.supports("session.wait_state") {
            if let Ok(state) = self.read_wait_state(session).await {
                return state.pending_input;
            }
        }
        self.broker_pending_input(session).await.unwrap_or_default()
    }

    async fn observe_wait(
        &self,
        session: &NativeSessionId,
        wait_id: &str,
        timeout: Duration,
    ) -> Result<WaitObservation, AdapterError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            // Native state changes wake the original wait. Short slices also
            // bound the time to discover broker-only input.
            let timeout_ms = remaining.min(Duration::from_millis(500)).as_millis().max(1) as u32;
            let response: WireWaitResult = self
                .call(
                    "session.wait",
                    self.fenced(json!({
                        "session_id": session.0, "wait_id": wait_id, "timeout_ms": timeout_ms,
                    })),
                )
                .await?;
            if !matches!(
                response.reason.as_str(),
                "idle" | "input-required" | "timeout"
            ) {
                return Err(AdapterError::Protocol("invalid source wait reason".into()));
            }
            let state = self.project_wait_state(session, response.state).await?;
            if !state.pending_input.is_empty() {
                return Ok(WaitObservation {
                    reason: WaitReason::InputRequired,
                    state,
                });
            }
            if response.reason == "idle" {
                return Ok(WaitObservation {
                    reason: WaitReason::Idle,
                    state,
                });
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(WaitObservation {
                    reason: WaitReason::Timeout,
                    state,
                });
            }
        }
    }

    async fn queue_update(
        &self,
        session: NativeSessionId,
        item: String,
        op: &str,
        content: Option<String>,
    ) -> Result<ExecutionOutcome, AdapterError> {
        // Keep one Host mutation at a time between the native version read
        // and its guarded update. A separate DSH client can still invalidate
        // that version, so the source CAS remains necessary.
        let operation = {
            let mut pending = self.queue_updates.lock().unwrap();
            pending.retain(|_, lock| lock.strong_count() > 0);
            pending
                .get(&session.0)
                .and_then(Weak::upgrade)
                .unwrap_or_else(|| {
                    let lock = Arc::new(QueueUpdateLock::new(()));
                    pending.insert(session.0.clone(), Arc::downgrade(&lock));
                    lock
                })
        };
        let _guard = operation.lock().await;
        let queue: Queue = self
            .call("queue.read", json!({"session_id": session.0}))
            .await?;
        if !queue.items.iter().any(|entry| entry.id == item) {
            return Ok(reject(
                RejectCode::NotFound,
                "queue item is no longer pending",
            ));
        }
        let mut params = json!({
            "session_id": session.0, "item_id": item, "op": op, "expected_version": queue.version,
        });
        if let Some(content) = content {
            params["content"] = json!(content);
        }
        let outcome = match self.mutate("queue.update", params).await {
            Ok(value) => command_outcome(&value, format!("queue:{item}")),
            Err(ExecutionOutcome::Rejected {
                code: RejectCode::NotFound,
                ..
            }) if op == "promote" => {
                reject(RejectCode::Conflict, "queued item changed before promotion")
            }
            Err(outcome) => outcome,
        };
        Ok(outcome)
    }

    pub async fn wait(
        &self,
        session: &NativeSessionId,
        timeout_ms: Option<u64>,
        after_seq: Option<i64>,
    ) -> Result<Value, AdapterError> {
        let mut params = json!({"session_id": session.0});
        if let Some(timeout) = timeout_ms {
            params["timeout_ms"] = json!(timeout);
        }
        if let Some(seq) = after_seq {
            params["after_seq"] = json!(seq);
        }
        if !self.hello.supports("session.wait") {
            return Err(AdapterError::Unsupported);
        }
        let deadline = Duration::from_millis(timeout_ms.unwrap_or(60_000).min(60_000) + 5_000);
        Ok(self
            .rpc
            .request_with_timeout("session.wait", self.fenced(params), deadline)
            .await?)
    }

    pub async fn wait_state(&self, session: &NativeSessionId) -> Result<Value, AdapterError> {
        self.call("session.wait_state", json!({"session_id": session.0}))
            .await
    }

    pub async fn cancel_wait(&self, session: &NativeSessionId) -> Result<Value, AdapterError> {
        self.call(
            "session.cancel_wait",
            self.fenced(json!({"session_id": session.0})),
        )
        .await
    }

    pub async fn cancel_question(&self, id: &str, guard: &str) -> Result<Value, AdapterError> {
        self.call(
            "question.cancel",
            self.fenced(json!({"question_id": id, "guard": guard})),
        )
        .await
    }
}

fn decode<T: DeserializeOwned>(method: &str, value: Value) -> Result<T, AdapterError> {
    serde_json::from_value(value)
        .map_err(|_| AdapterError::Protocol(format!("invalid DSH App Server {method} result")))
}

fn session_filter(session: Option<&NativeSessionId>) -> Value {
    session.map_or_else(|| json!({}), |session| json!({"session_id": session.0}))
}

fn required_str<'a>(value: &'a Value, field: &str) -> Result<&'a str, AdapterError> {
    value[field]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AdapterError::Protocol(format!("missing DSH App Server {field}")))
}

fn lifecycle_warning(value: &Value) -> Option<whalerein_hub::LifecycleWarning> {
    (value["warning_code"].as_str() == Some("workspace_attach_failed"))
        .then_some(whalerein_hub::LifecycleWarning::WorkspaceAttachFailed)
}

fn confirm(receipt: impl Into<String>) -> ExecutionOutcome {
    ExecutionOutcome::Confirmed(Receipt::new(receipt.into()))
}

fn reject(code: RejectCode, detail: &str) -> ExecutionOutcome {
    ExecutionOutcome::Rejected {
        code,
        detail: detail.into(),
    }
}

fn uncertain(detail: &str) -> ExecutionOutcome {
    ExecutionOutcome::Unknown {
        detail: detail.into(),
    }
}

/// `session.create` reports definite pre-invocation refusals as typed adapter
/// errors instead of the uncertain outcome a lost or unknown native reply
/// must keep. DSH only emits these codes for rejections that prove the write
/// did not happen; nested placement/preset failures stay `unavailable` and
/// remain uncertain.
fn create_error(failure: RpcFailure) -> AdapterError {
    match failure {
        RpcFailure::Remote(remote) => match remote.code {
            -32005 | -32003 => AdapterError::Rejected(RejectCode::Conflict),
            -32002 => AdapterError::Rejected(RejectCode::NotFound),
            -32600 | -32602 => AdapterError::Rejected(RejectCode::InvalidRequest),
            -32010 => AdapterError::Rejected(RejectCode::StaleTarget),
            -32011 => AdapterError::Rejected(RejectCode::ProtocolMismatch),
            _ => AdapterError::from(RpcFailure::Remote(remote)),
        },
        RpcFailure::FrameLimit => AdapterError::Rejected(RejectCode::InvalidRequest),
        RpcFailure::Busy => AdapterError::Rejected(RejectCode::Busy),
        other => AdapterError::from(other),
    }
}

fn command_error(method: &str, error: RpcFailure) -> ExecutionOutcome {
    match error {
        RpcFailure::Remote(remote) => {
            if method == "session.fork" && remote.code == -32005 {
                return reject(RejectCode::Conflict, "source_no_complete_turn");
            }
            let code = match remote.code {
                -32001 | -32601 => RejectCode::Unsupported,
                -32002 => RejectCode::NotFound,
                -32003 => RejectCode::Conflict,
                -32004 => RejectCode::Expired,
                -32005 if matches!(method, "session.send" | "session.cancel") => {
                    RejectCode::StaleTarget
                }
                -32005 => RejectCode::Conflict,
                -32010 => RejectCode::StaleTarget,
                -32011 => RejectCode::ProtocolMismatch,
                -32600 | -32602 => RejectCode::InvalidRequest,
                _ => return uncertain("DSH App Server did not prove the mutation outcome"),
            };
            reject(code, "DSH App Server rejected the mutation")
        }
        RpcFailure::Blocked => reject(
            RejectCode::ScopeDenied,
            "DSH App Server installation needs repair or a restart",
        ),
        RpcFailure::FrameLimit => reject(
            RejectCode::InvalidRequest,
            "request exceeds the DSH App Server frame limit",
        ),
        RpcFailure::Busy => reject(RejectCode::Busy, "too many active DSH App Server requests"),
        _ => uncertain("DSH App Server closed or timed out before confirming the mutation"),
    }
}

fn command_outcome(value: &Value, receipt: String) -> ExecutionOutcome {
    match value["outcome"].as_str() {
        Some("accepted" | "confirmed" | "cancelled") => confirm(receipt),
        Some("rejected" | "already_resolved") => {
            reject(RejectCode::Conflict, "DSH did not accept the mutation")
        }
        Some("expired") => reject(RejectCode::Expired, "DSH mutation expired"),
        _ => uncertain("DSH App Server did not confirm the mutation outcome"),
    }
}

#[async_trait]
impl AgentConnection for DshConnection {
    fn identity(&self) -> &InstanceIdentity {
        &self.identity
    }

    fn capabilities(&self) -> &CapabilitySet {
        &self.capabilities
    }

    async fn probe_live(&self) -> bool {
        self.rpc.ping(&self.identity.incarnation).await
    }

    async fn list_sessions(&self, cursor: Option<String>) -> Result<SessionPage, AdapterError> {
        let mut params = json!({"summary_only": true});
        if let Some(cursor) = cursor {
            params["cursor"] = json!(cursor);
        }
        let listed: WireSessionList = self.call("session.list", params).await?;
        let complete = listed.complete && listed.next_cursor.is_none();
        Ok(SessionPage {
            sessions: listed
                .items
                .into_iter()
                .map(|row| self.summary(row))
                .collect(),
            next_cursor: listed.next_cursor,
            completeness: if complete {
                Completeness::Complete
            } else {
                Completeness::Partial
            },
        })
    }

    async fn create_session(&self, request: CreateRequest) -> Result<CreatedSession, AdapterError> {
        let mut params = json!({});
        for (name, value) in [
            (
                "preferred_session_id",
                request.preferred_session.map(|id| id.0),
            ),
            ("cwd", request.cwd),
            ("workspace_id", request.workspace),
            ("preset", request.preset),
        ] {
            if let Some(value) = value {
                params[name] = json!(value);
            }
        }
        if !self.hello.supports("session.create") {
            return Err(AdapterError::Unsupported);
        }
        let value: Value = self
            .request("session.create", self.fenced(params))
            .await
            .map_err(create_error)
            .and_then(|value| decode("session.create", value))?;
        Ok(CreatedSession {
            native_id: NativeSessionId(required_str(&value, "session_id")?.into()),
            title: value["title"].as_str().unwrap_or_default().into(),
            warning: lifecycle_warning(&value),
        })
    }

    async fn read_history(
        &self,
        session: &NativeSessionId,
        cursor: Option<HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, AdapterError> {
        self.read_history_at(session, cursor, None, limit).await
    }

    async fn read_history_at(
        &self,
        session: &NativeSessionId,
        cursor: Option<HistoryCursor>,
        cut: Option<HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, AdapterError> {
        self.history_at(session, cursor, cut, limit, 0).await
    }

    async fn read_history_budgeted(
        &self,
        session: &NativeSessionId,
        cursor: Option<HistoryCursor>,
        cut: Option<HistoryCursor>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<HistoryPage, AdapterError> {
        self.history_at(session, cursor, cut, limit, max_bytes)
            .await
    }

    async fn read_message_reply(
        &self,
        session: &NativeSessionId,
        submitted_message_id: &str,
    ) -> Result<MessageReplyEvidence, AdapterError> {
        self.message_reply(session, submitted_message_id).await
    }

    async fn read_state(&self, session: &NativeSessionId) -> Result<RuntimeState, AdapterError> {
        let params = json!({"session_id": session.0});
        let (state, model_read) = if self.hello.supports("model.read") {
            let (state, model) = tokio::join!(
                self.session_state(session),
                self.call::<whalerein_hub::SessionModel>("model.read", params),
            );
            (state?, model.ok())
        } else {
            (self.session_state(session).await?, None)
        };
        let phase = if state.running {
            "running"
        } else if state.active {
            "idle"
        } else {
            "inactive"
        };
        let selection = model_read.as_ref().and_then(|model| {
            model
                .next
                .as_ref()
                .or(model.last_used.as_ref())
                .or(model.default_selection.as_ref())
        });
        let (selected_model, selected_effort) = selection.map_or((None, None), |selection| {
            (
                Some(format!("{}/{}", selection.provider, selection.model)),
                selection.effort.clone(),
            )
        });
        Ok(RuntimeState {
            session: session.clone(),
            phase: phase.into(),
            turn: state.turn_id.map(NativeTurnId),
            selected_model,
            selected_effort,
            model_read,
        })
    }

    async fn read_wait_state(&self, session: &NativeSessionId) -> Result<WaitState, AdapterError> {
        let response: WaitStateReply = self
            .call("session.wait_state", session_filter(Some(session)))
            .await?;
        self.project_wait_state(session, response.state).await
    }

    async fn wait_session(
        &self,
        session: &NativeSessionId,
        wait_id: &str,
        timeout: Duration,
        cancel: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<WaitObservation, AdapterError> {
        tokio::select! {
            biased;
            result = self.observe_wait(session, wait_id, timeout) => result,
            _ = cancel => {
                let _ = tokio::time::timeout(
                    Duration::from_millis(250),
                    self.call::<Value>("session.cancel_wait", self.fenced(json!({"session_id": session.0, "wait_id": wait_id}))),
                ).await;
                Err(AdapterError::Transport("source wait cancelled".into()))
            }
        }
    }

    async fn watch(
        &self,
        session: &NativeSessionId,
        interests: Interests,
    ) -> Result<WatchStream, AdapterError> {
        if !self.hello.supports("session.watch") {
            return Err(AdapterError::Unsupported);
        }
        let notifications = self.rpc.notifications();
        let reply: Value = self.call("session.watch", json!({
            "session_id": session.0,
            "interests": {
                "conversation": interests.conversation, "questions": interests.questions, "approvals": interests.approvals,
            },
        })).await?;
        let baseline = reply["baseline_seq"].as_i64().map(history_cursor);
        let mut watch = Watch {
            id: required_str(&reply, "watch_id")?.into(),
            session: session.clone(),
            scope: self.identity.incarnation.clone(),
            approval_id: None,
            projection: Projection::default(),
            history_head: None,
            live_revisions: HashMap::new(),
            interests,
        };
        let mut pending = Vec::new();
        if interests.approvals && self.hello.supports("approval.subscribe") {
            let subscription = self
                .call("approval.subscribe", session_filter(Some(session)))
                .await;
            let parsed = subscription.and_then(|reply: Value| {
                Ok((
                    required_str(&reply, "subscription_id")?.to_owned(),
                    decode("approval.subscribe", reply["pending"].clone())?,
                ))
            });
            match parsed {
                Ok((id, items)) => {
                    watch.approval_id = Some(id);
                    pending = items;
                }
                Err(error) => {
                    let _ = self
                        .rpc
                        .request("session.unwatch", json!({"watch_id": watch.id}))
                        .await;
                    return Err(error);
                }
            }
        }
        let (sender, events) = mpsc::channel(256);
        tokio::spawn(watch.run(Arc::clone(&self.rpc), notifications, sender, pending));
        Ok(WatchStream { baseline, events })
    }

    async fn models(&self, session: &NativeSessionId) -> Result<ModelCatalog, AdapterError> {
        let catalog: WireModelCatalog = self
            .call("model.list", json!({"session_id": session.0}))
            .await?;
        let groups = catalog
            .groups
            .into_iter()
            .map(|group| ModelGroup {
                name: if group.name.is_empty() {
                    group.id.clone()
                } else {
                    group.name
                },
                id: group.id,
                models: group
                    .models
                    .into_iter()
                    .map(|model| ModelOption {
                        label: if model.name.is_empty() {
                            model.id.clone()
                        } else {
                            model.name
                        },
                        id: model.id,
                        efforts: model
                            .reasoning
                            .as_ref()
                            .map(|reasoning| {
                                reasoning
                                    .efforts
                                    .iter()
                                    .map(|effort| effort.id.clone())
                                    .collect()
                            })
                            .unwrap_or_default(),
                        default_effort: model
                            .reasoning
                            .and_then(|reasoning| reasoning.default_effort),
                    })
                    .collect(),
            })
            .collect();
        Ok(ModelCatalog {
            groups,
            default_selection: catalog.default_selection.map(|selection| {
                whalerein_hub::ModelChoice {
                    provider: selection.provider,
                    model: selection.model,
                    effort: selection.effort,
                }
            }),
            failures: catalog
                .failures
                .into_iter()
                .map(|failure| whalerein_hub::ModelProviderFailure {
                    id: failure.id,
                    name: failure.name,
                })
                .collect(),
            effect_scope: catalog.effect_scope,
        })
    }

    async fn queue(&self, session: &NativeSessionId) -> Result<QueueSnapshot, AdapterError> {
        let params = json!({"session_id": session.0});
        let running = if self.hello.supports("session.state") {
            let result: Value = self.call("session.state", params.clone()).await?;
            let state: WireSessionState = decode("session.state", result["state"].clone())?;
            // A cold session has no observable native inbox. Preserve that
            // distinction without loading the session just to list its queue.
            if result["state"].get("queue").is_some_and(Value::is_null) {
                return Ok(QueueSnapshot {
                    available: false,
                    running: state.running,
                    entries: Vec::new(),
                });
            }
            state.running
        } else {
            false
        };
        let queue: Queue = self.call("queue.read", params).await?;
        Ok(QueueSnapshot {
            available: true,
            running,
            entries: queue_entries(queue.items, running),
        })
    }

    async fn approvals(
        &self,
        session: Option<&NativeSessionId>,
    ) -> Result<Vec<ApprovalRequest>, AdapterError> {
        if !self.hello.supports("approval.list") {
            return Ok(Vec::new());
        }
        let result: Value = self.call("approval.list", session_filter(session)).await?;
        let items: Vec<ApprovalItem> = decode("approval.list", result["items"].clone())?;
        Ok(items.into_iter().map(approval).collect())
    }

    async fn questions(
        &self,
        session: Option<&NativeSessionId>,
    ) -> Result<Vec<QuestionRequest>, AdapterError> {
        Ok(self
            .question_items(session)
            .await?
            .into_iter()
            .flat_map(|batch| {
                batch
                    .questions
                    .into_iter()
                    .map(move |question| QuestionRequest {
                        native_id: format!("{}\u{1f}{}", batch.question_id, question.id),
                        session: NativeSessionId(batch.session_id.clone()),
                        turn: None,
                        prompt: question.question,
                        options: question
                            .options
                            .into_iter()
                            .map(|option| QuestionOption {
                                id: option.label.clone(),
                                label: option.label,
                            })
                            .collect(),
                        allows_free_text: true,
                        answers: Some(if question.multi_select { 0 } else { 1 }),
                        version: batch.version,
                        expires_at_unix_ms: batch.expires_at_unix_ms.unwrap_or(0),
                        native_guard: batch.guard.clone(),
                    })
            })
            .collect())
    }

    fn supports_question_inventory(&self) -> bool {
        self.hello.supports("question.list")
    }

    fn supports_question_batches(&self) -> bool {
        self.hello.supports("question.list_stamp")
            && self.hello.supports("question.answer_admission")
    }

    async fn question_batches(
        &self,
        session: &NativeSessionId,
    ) -> Result<NativeQuestionInventory, AdapterError> {
        let response = self.question_inventory(Some(session), true).await?;
        let invalid = || AdapterError::Protocol("invalid DSH question inventory".into());
        let stamp = response
            .stamp
            .filter(|stamp| !stamp.observation_epoch.is_empty())
            .ok_or_else(invalid)?;
        let batches = response
            .items
            .into_iter()
            .map(|item| {
                let phase = match item.state.as_str() {
                    "open" => NativeQuestionPhase::Open,
                    "continued" => NativeQuestionPhase::Continued,
                    "reply_queued" => NativeQuestionPhase::ReplyQueued,
                    _ => return Err(invalid()),
                };
                if item.session_id != session.0
                    || item.question_id.is_empty()
                    || item.guard.is_empty()
                    || item.content.is_some_and(|content| {
                        !item.questions.is_empty()
                            || content.serialized_bytes == 0
                            || content.minimum_wire_bytes > content.serialized_bytes
                    })
                {
                    return Err(invalid());
                }
                Ok(NativeQuestionBatch {
                    native_id: item.question_id,
                    session: session.clone(),
                    source_epoch: item
                        .source_epoch
                        .filter(|epoch| !epoch.is_empty())
                        .ok_or_else(invalid)?,
                    native_guard: item.guard,
                    version: u64::try_from(item.version).map_err(|_| invalid())?,
                    answerable: item.answerable.ok_or_else(invalid)?,
                    phase,
                    questions: item.questions,
                    deferred_content: item.content,
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(NativeQuestionInventory { stamp, batches })
    }

    async fn question_content(
        &self,
        batch: &NativeQuestionBatch,
        content: whalerein_hub::question::NativeQuestionContent,
    ) -> Result<Vec<whalerein_hub::question::NativeQuestionItem>, AdapterError> {
        self.read_question_content(batch, content).await
    }

    fn supports_question_answer_cancellation(&self) -> bool {
        self.hello.supports("question.abort_answer")
    }

    async fn answer_question_batch(
        &self,
        batch: &NativeQuestionBatch,
        answers: &[BatchAnswerItem],
        cancel: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Result<ExecutionOutcome, AdapterError> {
        let expected = match batch.phase {
            NativeQuestionPhase::Open => "confirmed",
            NativeQuestionPhase::Continued => "reply_queued",
            NativeQuestionPhase::ReplyQueued => {
                return Ok(reject(
                    RejectCode::Conflict,
                    "question reply already queued",
                ))
            }
        };
        let mut params = json!({
            "question_id": batch.native_id, "guard": batch.native_guard,
            "answer": { "answers": answers }, "admission_receipt": true,
            "preserve_native_selection": true,
        });
        let result = if let Some(cancel) = cancel {
            let token = hex::encode(whalerein_hub::util::random_bytes(16));
            params["answer_id"] = json!(token);
            let mut active = OpenAnswerRpc {
                transport: Arc::clone(&self.rpc),
                abort: Some(self.fenced(json!({ "answer_id": token }))),
            };
            tokio::select! {
                biased;
                _ = cancel => {
                    active.cancel().await;
                    return Ok(uncertain("question answer was cancelled"));
                }
                outcome = self.mutate("question.answer", params) => {
                    if !matches!(outcome, Err(ExecutionOutcome::Unknown { .. })) {
                        active.abort = None;
                    }
                    outcome
                }
            }
        } else {
            self.mutate("question.answer", params).await
        };
        let value = match result {
            Ok(value) => value,
            Err(outcome) => return Ok(outcome),
        };
        if value["outcome"] == expected {
            return Ok(confirm("question answer"));
        }
        Ok(match value["outcome"].as_str() {
            Some("already_resolved" | "rejected") => {
                reject(RejectCode::Conflict, "question is no longer answerable")
            }
            Some("expired") => reject(RejectCode::Expired, "question expired"),
            _ => uncertain("DSH did not confirm the requested question answer"),
        })
    }

    async fn cancel_question_batch(
        &self,
        batch: &NativeQuestionBatch,
    ) -> Result<ExecutionOutcome, AdapterError> {
        if batch.phase != NativeQuestionPhase::Open {
            return Ok(reject(
                RejectCode::Unsupported,
                "continued questions cannot be cancelled",
            ));
        }
        let params = json!({
            "question_id": batch.native_id,
            "guard": batch.native_guard,
        });
        let value = match self.mutate("question.cancel", params).await {
            Ok(value) => value,
            Err(outcome) => return Ok(outcome),
        };
        Ok(match value["outcome"].as_str() {
            Some("cancelled") => confirm("question cancel"),
            Some("already_resolved" | "rejected") => {
                reject(RejectCode::Conflict, "question is no longer open")
            }
            Some("expired") => reject(RejectCode::Expired, "question expired"),
            _ => uncertain("DSH did not confirm the requested question cancellation"),
        })
    }

    async fn execute(&self, command: NativeCommand) -> Result<ExecutionOutcome, AdapterError> {
        let (method, params, receipt) = match command {
            NativeCommand::Send {
                request_id,
                session,
                input,
            } => {
                let mut params = json!({"session_id": session.0, "request_id": request_id});
                let (text, images) = match input {
                    TurnInput::Text(text) => (text, Vec::new()),
                    TurnInput::Steer { turn, text } => {
                        params["mode"] = json!("steer");
                        params["expected_turn"] = json!(turn.0);
                        (text, Vec::new())
                    }
                    TurnInput::WithImages { text, images } => (text, images),
                    TurnInput::Deliver { text, images, mode } => {
                        if mode == DeliveryMode::StartIfIdle
                            && self.session_state(&session).await?.running
                        {
                            return Ok(reject(
                                RejectCode::Conflict,
                                "session already has a running turn",
                            ));
                        }
                        // A turn may start after the precheck. Use native
                        // queue placement instead of replacing that work.
                        if mode == DeliveryMode::Steer {
                            params["mode"] = json!("steer");
                        }
                        (text, images)
                    }
                };
                params["content"] = json!(text);
                if !images.is_empty() {
                    params["attachments"] = Value::Array(images.into_iter().map(|image| {
                            json!({
                                "type": "image", "mediaType": image.media_type, "name": image.name,
                                "data": STANDARD.encode(image.data),
                            })
                    }).collect());
                }
                ("session.send", params, request_id)
            }
            NativeCommand::Interrupt { session, turn } => {
                let mut params = json!({"session_id": session.0});
                if let Some(turn) = turn {
                    params["expected_turn"] = json!(turn.0);
                }
                ("session.cancel", params, format!("cancel:{}", session.0))
            }
            NativeCommand::Fork { session, from_turn } => {
                let mut params = json!({"session_id": session.0});
                if let Some(turn) = from_turn {
                    let Ok(cut) = turn.0.parse::<u64>() else {
                        return Ok(reject(
                            RejectCode::InvalidRequest,
                            "fork position is invalid",
                        ));
                    };
                    params["at_seq"] = json!(cut);
                }
                ("session.fork", params, String::new())
            }
            NativeCommand::SetModel {
                session,
                model,
                effort,
            } => {
                let Some((provider, name)) = model.split_once('/') else {
                    return Ok(reject(
                        RejectCode::InvalidRequest,
                        "model id must be provider/model",
                    ));
                };
                let mut params =
                    json!({"session_id": session.0, "provider": provider, "model": name});
                if let Some(effort) = effort {
                    params["effort"] = json!(effort);
                }
                ("model.select", params, String::new())
            }
            NativeCommand::QueueEdit {
                session,
                item,
                text,
            } => {
                return self.queue_update(session, item, "edit", Some(text)).await;
            }
            NativeCommand::QueueRemove { session, item } => {
                return self.queue_update(session, item, "remove", None).await;
            }
            NativeCommand::QueuePromote { session, item } => {
                return self.queue_update(session, item, "promote", None).await;
            }
            _ => return Err(AdapterError::Unsupported),
        };
        let value = match self.mutate(method, params).await {
            Ok(value) => value,
            Err(outcome) => return Ok(outcome),
        };
        Ok(match method {
            "session.fork" => match required_str(&value, "session_id") {
                Ok(child) => {
                    let mut receipt = Receipt::new(child);
                    receipt.lifecycle_warning = lifecycle_warning(&value);
                    ExecutionOutcome::Confirmed(receipt)
                }
                Err(_) => uncertain("DSH did not identify the resulting fork"),
            },
            "model.select" => {
                match decode::<WireModelSelection>("model.select", value["selected"].clone()) {
                    Ok(selected) => {
                        let (Ok(scope), Ok(persistence)) = (
                            required_str(&value, "effect_scope"),
                            required_str(&value, "default_persistence"),
                        ) else {
                            return Ok(uncertain(
                                "DSH App Server did not describe the selection effect",
                            ));
                        };
                        let mut receipt =
                            Receipt::new(format!("model:{}/{}", selected.provider, selected.model));
                        receipt.model_selection =
                            Some(Box::new(whalerein_hub::ModelSelectionReceipt {
                                provider: selected.provider,
                                model: selected.model,
                                effort: selected.effort,
                                effect_scope: scope.into(),
                                default_persistence: persistence.into(),
                            }));
                        ExecutionOutcome::Confirmed(receipt)
                    }
                    Err(_) => uncertain("DSH App Server did not report the selected model"),
                }
            }
            _ => command_outcome(&value, receipt),
        })
    }

    async fn resolve_approval(
        &self,
        request: &ApprovalRequest,
        decision: Decision,
    ) -> Result<ExecutionOutcome, AdapterError> {
        let decision = match decision {
            Decision::Approve => "approve",
            Decision::Reject => "reject",
        };
        let value = match self
            .mutate(
                "approval.decide",
                json!({
                    "approval_id": request.native_id, "guard": request.native_guard,
                    "version": request.version, "decision": decision,
                }),
            )
            .await
        {
            Ok(value) => value,
            Err(outcome) => return Ok(outcome),
        };
        if value["outcome"] == "confirmed"
            && (value["winner"]
                .as_str()
                .is_some_and(|winner| winner != "remote")
                || value["decision"]
                    .as_str()
                    .is_some_and(|actual| actual != decision))
        {
            return Ok(uncertain(
                "DSH approval receipt did not match the submitted decision",
            ));
        }
        Ok(command_outcome(
            &value,
            format!("approval:{}:{}", request.native_id, request.version),
        ))
    }

    async fn answer_question(
        &self,
        request: &QuestionRequest,
        answer: QuestionAnswer,
    ) -> Result<ExecutionOutcome, AdapterError> {
        let Some((batch_id, item_id)) = request.native_id.split_once('\u{1f}') else {
            return Ok(reject(RejectCode::InvalidRequest, "question id is invalid"));
        };
        let batches = self.question_items(Some(&request.session)).await?;
        let Some(batch) = batches
            .into_iter()
            .find(|item| item.question_id == batch_id)
        else {
            return Ok(reject(
                RejectCode::Conflict,
                "DSH question was already resolved",
            ));
        };
        if batch.guard != request.native_guard || batch.version != request.version {
            return Ok(reject(RejectCode::StaleTarget, "DSH question changed"));
        }
        if !batch
            .questions
            .iter()
            .any(|question| question.id == item_id)
        {
            return Ok(reject(
                RejectCode::NotFound,
                "DSH question item is unavailable",
            ));
        }
        let answers: Vec<_> = batch
            .questions
            .into_iter()
            .map(|question| {
                if question.id == item_id {
                    let mut item = json!({"id": item_id, "selected": answer.selected});
                    if let Some(text) = &answer.free_text {
                        item["custom"] = json!(text);
                    }
                    item
                } else {
                    json!({"id": question.id, "selected": []})
                }
            })
            .collect();
        let value = match self.mutate("question.answer", json!({
            "question_id": batch_id, "guard": request.native_guard, "answer": {"answers": answers},
        })).await {
            Ok(value) => value,
            Err(outcome) => return Ok(outcome),
        };
        Ok(command_outcome(&value, format!("question:{batch_id}")))
    }

    async fn open_attachment(
        &self,
        session: &NativeSessionId,
        reference: &NativeAttachmentRef,
    ) -> Result<SourceAttachment, AdapterError> {
        let mut native =
            json!({"attachmentId": reference.attachment_id, "mediaType": reference.media_type});
        if let Some(width) = reference.width {
            native["width"] = json!(width);
        }
        if let Some(height) = reference.height {
            native["height"] = json!(height);
        }
        if let Some(bytes) = reference.bytes {
            native["bytes"] = json!(bytes);
        }
        if let Some(name) = &reference.name {
            native["name"] = json!(name);
        }
        let opened: OpenAttachment = self
            .call(
                "attachment.open",
                json!({
                    "session_id": session.0, "attachment_ref": native,
                }),
            )
            .await?;
        let mut attachments = self
            .attachments
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = now_ms();
        attachments.retain(|_, entry| entry.deadline > now);
        if opened.handle.is_empty()
            || opened.max_chunk_bytes == 0
            || opened.expires_at_unix_ms <= now
            || attachments.len() >= 64
        {
            return Err(AdapterError::Protocol(
                "DSH App Server returned an invalid attachment handle".into(),
            ));
        }
        attachments.insert(
            opened.handle.clone(),
            Attachment {
                size: opened.size,
                deadline: opened.expires_at_unix_ms,
                max_chunk: opened.max_chunk_bytes.min(4 * 1024 * 1024),
            },
        );
        Ok(SourceAttachment {
            native_handle: opened.handle,
            media_type: opened.media_type,
            name: opened.name,
            size: opened.size,
        })
    }

    async fn pull_attachment(
        &self,
        handle: &str,
        offset: u64,
        max_bytes: u32,
    ) -> Result<SourceAttachmentChunk, AdapterError> {
        let opened = self
            .attachments
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(handle)
            .copied()
            .filter(|entry| now_ms() < entry.deadline)
            .ok_or_else(|| {
                AdapterError::AttachmentRejected(
                    "DSH attachment handle is unavailable or expired".into(),
                )
            })?;
        let max_bytes = max_bytes.clamp(1, opened.max_chunk);
        let chunk: AttachmentChunk = self
            .call(
                "attachment.pull",
                json!({
                    "handle": handle, "offset": offset, "max_bytes": max_bytes,
                }),
            )
            .await?;
        let data = STANDARD
            .decode(chunk.data_base64)
            .map_err(|_| AdapterError::Protocol("DSH attachment chunk is not base64".into()))?;
        let sha256 = chunk
            .sha256_hex
            .map(hex::decode)
            .transpose()
            .map_err(|_| AdapterError::Protocol("DSH attachment checksum is invalid".into()))?;
        let end = offset.checked_add(data.len() as u64);
        if chunk.offset != offset
            || data.len() != chunk.length
            || data.len() > max_bytes as usize
            || end.is_none_or(|end| end > opened.size)
            || (chunk.final_chunk
                && (chunk.total_size != Some(opened.size)
                    || end != Some(opened.size)
                    || sha256.as_ref().is_none_or(|hash| hash.len() != 32)))
            || (!chunk.final_chunk && (data.is_empty() || end == Some(opened.size)))
        {
            return Err(AdapterError::Protocol(
                "DSH attachment chunk bounds are invalid".into(),
            ));
        }
        #[cfg(feature = "fixture-hooks")]
        if let Some(path) = std::env::var_os("WHALEREIN_FIXTURE_ATTACHMENT_PULL_COUNTS") {
            use std::io::Write;
            let mut facts = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|error| AdapterError::Internal(error.to_string()))?;
            writeln!(facts, "{offset} {}", data.len())
                .map_err(|error| AdapterError::Internal(error.to_string()))?;
        }
        Ok(SourceAttachmentChunk {
            data,
            offset,
            total_size: opened.size,
            final_chunk: chunk.final_chunk,
            sha256,
        })
    }

    async fn close_attachment(&self, handle: &str, cancel: bool) -> Result<(), AdapterError> {
        let _: Value = self
            .call(
                "attachment.close",
                json!({"handle": handle, "cancel": cancel}),
            )
            .await?;
        self.attachments
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(handle);
        Ok(())
    }
}

impl DshConnection {
    fn summary(&self, row: WireSessionSummary) -> SessionSummary {
        let projection_values = row
            .projections
            .as_ref()
            .map(|projection| &projection.values);
        let title = projection_values
            .and_then(|values| values["title"].as_str())
            .filter(|title| !title.is_empty())
            .unwrap_or(&row.session_id)
            .into();
        SessionSummary {
            native_id: NativeSessionId(row.session_id),
            title,
            cwd: row.cwd,
            updated_at_unix_ms: row.updated_at,
            scope: ScopeProof {
                store_id: Some(self.identity.registration.clone()),
                proved_membership: true,
                evidence: "session.list".into(),
            },
            verified_target: true,
            running: row.running,
            queued_prompts: row.queued_prompts,
            archived: row.archived,
            needs_confirmation: row.needs_confirmation,
        }
    }
}

struct Watch {
    id: String,
    session: NativeSessionId,
    scope: String,
    approval_id: Option<String>,
    projection: Projection,
    history_head: Option<HistoryCursor>,
    live_revisions: HashMap<String, i64>,
    interests: Interests,
}

fn history_cursor(sequence: i64) -> HistoryCursor {
    HistoryCursor(format!("seq:{sequence}"))
}

impl Watch {
    async fn run(
        mut self,
        rpc: Arc<Transport>,
        mut notifications: broadcast::Receiver<Notification>,
        sender: mpsc::Sender<SourceEvent>,
        pending: Vec<ApprovalItem>,
    ) {
        let mut closed = rpc.closed();
        for item in pending {
            if sender
                .send(SourceEvent::ApprovalRequested(approval(item)))
                .await
                .is_err()
            {
                break;
            }
        }
        loop {
            let next = tokio::select! {
                _ = sender.closed() => break,
                _ = closed.wait_for(|closed| *closed) => break,
                notification = notifications.recv() => notification,
            };
            let events = match next {
                Ok(notification) => self.project(notification),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.projection = Projection::default();
                    self.history_head = None;
                    self.live_revisions.clear();
                    vec![self.gap("app-server-watch-overflow")]
                }
                Err(broadcast::error::RecvError::Closed) => break,
            };
            for event in events {
                if sender.send(event).await.is_err() {
                    break;
                }
            }
        }
        let unwatch = rpc.request("session.unwatch", json!({"watch_id": self.id}));
        if let Some(id) = &self.approval_id {
            let unsubscribe = rpc.request("approval.unsubscribe", json!({"subscription_id": id}));
            let _ = tokio::join!(unwatch, unsubscribe);
        } else {
            let _ = unwatch.await;
        }
    }

    fn project(&mut self, notification: Notification) -> Vec<SourceEvent> {
        let params = notification.params;
        match notification.method.as_str() {
            "approval.changed"
                if self.approval_id.as_deref() == params["subscription_id"].as_str()
                    && self.approval_id.is_some() =>
            {
                let Some(item) = serde_json::from_value::<ApprovalItem>(params["approval"].clone())
                    .ok()
                    .filter(|item| item.session_id == self.session.0)
                else {
                    return vec![self.gap("invalid-approval-event")];
                };
                match params["kind"].as_str() {
                    Some("asked") => vec![SourceEvent::ApprovalRequested(approval(item))],
                    Some("resolved" | "cancelled" | "expired") => {
                        vec![SourceEvent::ApprovalResolved {
                            native_id: item.approval_id,
                        }]
                    }
                    _ => Vec::new(),
                }
            }
            "question.changed" if self.matches(&params) && self.interests.questions => {
                vec![SourceEvent::QuestionsChanged {
                    session: self.session.clone(),
                }]
            }
            "session.gap" if self.matches(&params) => {
                self.projection = Projection::default();
                self.history_head = None;
                self.live_revisions.clear();
                vec![self.gap("app-server-watch-gap")]
            }
            "session.event" if self.matches(&params) && self.interests.conversation => {
                self.follow(&params["event"])
            }
            _ => Vec::new(),
        }
    }

    fn matches(&self, params: &Value) -> bool {
        params["watch_id"] == self.id && params["session_id"] == self.session.0
    }

    fn follow(&mut self, frame: &Value) -> Vec<SourceEvent> {
        match frame["type"].as_str() {
            Some("snapshot") => {
                let Some(cursor) = frame["cursor"].as_i64() else {
                    return vec![self.gap("invalid-native-watch-snapshot")];
                };
                let mut messages = Vec::new();
                if let Some(records) = frame["records"].as_array() {
                    for record in records {
                        if let Ok(event) =
                            serde_json::from_value::<WireSessionEvent>(record["event"].clone())
                        {
                            messages.extend(self.projection.messages(&event));
                        }
                    }
                }
                // Even an empty snapshot establishes a Source cursor for
                // the first subsequent committed batch.
                let cursor = history_cursor(cursor);
                self.history_head = Some(cursor.clone());
                let mut out = vec![SourceEvent::HistoryBatch {
                    session: self.session.clone(),
                    from: None,
                    messages,
                    cursor,
                }];
                if let Some(baseline) = frame.get("assistantStream") {
                    if let Some((attempt, revision, updates)) = live_from_native_baseline(baseline)
                    {
                        self.live_revisions.insert(attempt.clone(), revision);
                        out.extend(updates.into_iter().map(|update| SourceEvent::Live {
                            session: self.session.clone(),
                            attempt: attempt.clone(),
                            update,
                        }));
                    }
                }
                out
            }
            Some("event") => {
                let Ok(event) = serde_json::from_value::<WireSessionEvent>(frame["event"].clone())
                else {
                    return vec![self.gap("invalid-native-watch-event")];
                };
                let mut messages = self.projection.messages(&event);
                if event.kind == "assistant/message" {
                    if let Some(attempt) = frame["attempt_id"].as_str().filter(|id| !id.is_empty())
                    {
                        for message in &mut messages {
                            if message.role == "assistant" {
                                message.origin_attempt = Some(attempt.into());
                            }
                        }
                    }
                }
                let mut out = Vec::new();
                if !messages.is_empty() {
                    let cursor = history_cursor(event.seq);
                    let from = self.history_head.replace(cursor.clone());
                    out.push(SourceEvent::HistoryBatch {
                        session: self.session.clone(),
                        from,
                        messages,
                        cursor,
                    });
                }
                match event.kind.as_str() {
                    "turn/start" => out.push(SourceEvent::RunPhaseChanged {
                        session: self.session.clone(),
                        running: true,
                    }),
                    "turn/end" | "session/interrupted" => out.push(SourceEvent::RunPhaseChanged {
                        session: self.session.clone(),
                        running: false,
                    }),
                    _ => {}
                }
                out
            }
            Some("assistant-stream") => {
                let frame = &frame["frame"];
                let Some((attempt, update)) = live_from_native_frame(frame) else {
                    return Vec::new();
                };
                let revision = frame["revision"].as_i64().unwrap_or_default();
                if self
                    .live_revisions
                    .get(&attempt)
                    .is_some_and(|seen| *seen >= revision)
                {
                    return Vec::new();
                }
                if self.live_revisions.len() >= 64 && !self.live_revisions.contains_key(&attempt) {
                    self.live_revisions.clear();
                }
                self.live_revisions.insert(attempt.clone(), revision);
                vec![SourceEvent::Live {
                    session: self.session.clone(),
                    attempt,
                    update,
                }]
            }
            _ => Vec::new(),
        }
    }

    fn gap(&self, reason: &str) -> SourceEvent {
        SourceEvent::Gap {
            scope: self.scope.clone(),
            reason: reason.into(),
        }
    }
}

fn approval(item: ApprovalItem) -> ApprovalRequest {
    ApprovalRequest {
        native_id: item.approval_id,
        session: NativeSessionId(item.session_id),
        turn: item.turn_id.map(NativeTurnId),
        tool_name: item.tool_name,
        call_id: item.call_id,
        reason: item.reason,
        version: item.version,
        expires_at_unix_ms: item.expires_at_unix_ms,
        native_guard: item.guard,
    }
}

fn queue_entries(items: Vec<WireQueuedItem>, running: bool) -> Vec<QueueEntry> {
    use whalerein_hub::{
        HistoryBlock, NoticeCategory, NoticeContent, NoticeState, QueueAction, QueuePlacement,
    };
    items
        .into_iter()
        .enumerate()
        .map(|(position, item)| {
            let placement = match item.placement.as_str() {
                "queued" => QueuePlacement::Queued,
                "steering" => QueuePlacement::Steering,
                "context" => QueuePlacement::Context,
                _ => QueuePlacement::Unspecified,
            };
            let delivery_id = item.rpc_id.filter(|id| {
                !id.is_empty()
                    && matches!(placement, QueuePlacement::Queued | QueuePlacement::Steering)
            });
            let (actions, mut blocks) = if delivery_id.is_some() {
                let mut actions = vec![QueueAction::Edit, QueueAction::Remove];
                if running && placement == QueuePlacement::Queued {
                    actions.push(QueueAction::Promote);
                }
                (actions, queue_content_blocks(&Value::Array(item.content)))
            } else {
                (
                    Vec::new(),
                    vec![HistoryBlock::Notice(NoticeContent {
                        category: NoticeCategory::Omission,
                        state: NoticeState::Completed,
                        summary: Some("Content is unavailable in this projection".into()),
                    })],
                )
            };
            // A queued attachment is visible as metadata. Only a committed
            // message can issue a reference that survives editing or withdrawal.
            for block in &mut blocks {
                if let HistoryBlock::Attachment(attachment) = block {
                    attachment.available = false;
                    attachment.native = None;
                }
            }
            let text = blocks
                .iter()
                .filter_map(|block| match block {
                    HistoryBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            QueueEntry {
                native_id: item.id,
                delivery_id,
                position: position as u32,
                text,
                placement,
                actions,
                blocks,
            }
        })
        .collect()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::RpcError;

    #[test]
    fn known_rpc_failures_distinguish_rejection_from_uncertainty() {
        let cases = [
            (-32001, "model.select", RejectCode::Unsupported),
            (-32002, "session.send", RejectCode::NotFound),
            (-32003, "approval.decide", RejectCode::Conflict),
            (-32004, "approval.decide", RejectCode::Expired),
            (-32005, "session.cancel", RejectCode::StaleTarget),
            (-32005, "queue.update", RejectCode::Conflict),
            (-32010, "session.fork", RejectCode::StaleTarget),
            (-32011, "session.fork", RejectCode::ProtocolMismatch),
            (-32602, "session.fork", RejectCode::InvalidRequest),
        ];
        for (rpc, method, expected) in cases {
            assert!(
                matches!(command_error(method, RpcFailure::Remote(RpcError { code: rpc })),
                ExecutionOutcome::Rejected { code, .. } if code == expected)
            );
        }
        for rpc in [-32012, -32013, -32603] {
            assert!(
                command_error("session.send", RpcFailure::Remote(RpcError { code: rpc }))
                    .is_unknown()
            );
        }
        for (error, expected) in [
            (RpcFailure::FrameLimit, RejectCode::InvalidRequest),
            (RpcFailure::Busy, RejectCode::Busy),
            (RpcFailure::Blocked, RejectCode::ScopeDenied),
        ] {
            assert!(matches!(command_error("session.send", error),
                ExecutionOutcome::Rejected { code, .. } if code == expected));
        }
        assert!(command_outcome(&json!({"outcome":"unknown"}), String::new()).is_unknown());
        assert!(matches!(
            command_outcome(&json!({"outcome":"expired"}), String::new()),
            ExecutionOutcome::Rejected {
                code: RejectCode::Expired,
                ..
            }
        ));
    }

    #[test]
    fn create_refusals_are_definite_only_for_proven_pre_write_failures() {
        for (rpc, expected) in [
            (-32005, AdapterError::Rejected(RejectCode::Conflict)),
            (-32003, AdapterError::Rejected(RejectCode::Conflict)),
            (-32002, AdapterError::Rejected(RejectCode::NotFound)),
            (-32600, AdapterError::Rejected(RejectCode::InvalidRequest)),
            (-32602, AdapterError::Rejected(RejectCode::InvalidRequest)),
            (-32010, AdapterError::Rejected(RejectCode::StaleTarget)),
            (-32011, AdapterError::Rejected(RejectCode::ProtocolMismatch)),
            (-32016, AdapterError::CreateWorkspaceNotFound),
            (-32017, AdapterError::CreatePresetNotFound),
        ] {
            assert_eq!(
                format!(
                    "{:?}",
                    create_error(RpcFailure::Remote(RpcError { code: rpc }))
                ),
                format!("{expected:?}"),
                "create RPC code {rpc}"
            );
        }
        // A refusal that may follow the native write, or an unclassified reply,
        // must keep the uncertain outcome.
        for rpc in [-32012, -32013, -32603] {
            assert!(matches!(
                create_error(RpcFailure::Remote(RpcError { code: rpc })),
                AdapterError::Protocol(_)
            ));
        }
        assert!(matches!(
            create_error(RpcFailure::Remote(RpcError { code: -32015 })),
            AdapterError::ResponseTooLarge
        ));
        assert!(matches!(
            create_error(RpcFailure::FrameLimit),
            AdapterError::Rejected(RejectCode::InvalidRequest)
        ));
        assert!(matches!(
            create_error(RpcFailure::Busy),
            AdapterError::Rejected(RejectCode::Busy)
        ));
        assert!(matches!(
            create_error(RpcFailure::Timeout),
            AdapterError::Transport(_)
        ));
    }

    /// Read, observe and control calls convert RPC failures through
    /// `From<RpcFailure>`. The App Server's application-level rejections
    /// (not-found, already-resolved, expired, guard/incarnation mismatch,
    /// protocol mismatch, invalid request/params) are definite outcomes and
    /// must stay typed rejections so Hub can answer with the matching wire
    /// code instead of collapsing them into an uncertain protocol failure.
    #[test]
    fn read_rpc_rejections_keep_their_definite_classification() {
        for (rpc, expected) in [
            (-32002, RejectCode::NotFound),
            (-32003, RejectCode::Conflict),
            (-32004, RejectCode::Expired),
            (-32005, RejectCode::StaleTarget),
            (-32010, RejectCode::StaleTarget),
            (-32011, RejectCode::ProtocolMismatch),
            (-32600, RejectCode::InvalidRequest),
            (-32602, RejectCode::InvalidRequest),
        ] {
            assert_eq!(
                format!(
                    "{:?}",
                    AdapterError::from(RpcFailure::Remote(RpcError { code: rpc }))
                ),
                format!("{:?}", AdapterError::Rejected(expected)),
                "read RPC code {rpc}"
            );
        }
        // Replies that may follow a native mutation, or that name no definite
        // native rejection, must stay uncertain for non-command callers.
        for rpc in [-32012, -32013, -32603] {
            assert!(
                matches!(
                    AdapterError::from(RpcFailure::Remote(RpcError { code: rpc })),
                    AdapterError::Protocol(_)
                ),
                "read RPC code {rpc} must remain uncertain"
            );
        }
        assert!(matches!(
            AdapterError::from(RpcFailure::Remote(RpcError { code: -32015 })),
            AdapterError::ResponseTooLarge
        ));
    }

    #[test]
    fn queue_context_blocks_stay_visible_without_action_authority() {
        let items = json!([
            {"id":"native:steering","rpcId":"m1","placement":"steering","content":[{"type":"text","text":"fixture"}]},
            {"id":"native:context","rpcId":"m2","placement":"context","content":[{"type":"text","text":"private fixture"}]},
            {"id":"native:unknown"},
            {"id":"native:queued","rpcId":"m3","placement":"queued","content":[
                {"type":"text","text":"fixture"},
                {"type":"image","attachment":{"attachmentId":"native-image","mediaType":"image/png","bytes":12}}
            ]},
        ]);
        let idle = queue_entries(serde_json::from_value(items.clone()).unwrap(), false);
        assert_eq!(idle[3].actions.len(), 2);
        let entries = queue_entries(serde_json::from_value(items).unwrap(), true);
        assert_eq!(
            entries[0].placement,
            whalerein_hub::QueuePlacement::Steering
        );
        assert_eq!(entries[0].delivery_id.as_deref(), Some("m1"));
        assert_eq!(entries[0].actions.len(), 2);
        assert_eq!(entries[3].delivery_id.as_deref(), Some("m3"));
        assert!(matches!(
            &entries[3].blocks[1],
            whalerein_hub::HistoryBlock::Attachment(attachment)
                if !attachment.available && attachment.native.is_none() && attachment.size == 12
        ));

        assert!(entries[3]
            .actions
            .contains(&whalerein_hub::QueueAction::Promote));
        assert_eq!(entries[1].placement, whalerein_hub::QueuePlacement::Context);
        assert!(entries[1].delivery_id.is_none());
        assert!(entries[1].actions.is_empty());
        assert!(entries[1].text.is_empty());
        assert_eq!(entries[1].blocks.len(), 1);
        assert_eq!(
            entries[2].placement,
            whalerein_hub::QueuePlacement::Unspecified
        );
    }

    #[test]
    fn committed_watch_batches_use_the_previous_delivered_cursor() {
        let mut watch = Watch {
            id: "watch".into(),
            session: NativeSessionId("session".into()),
            scope: "scope".into(),
            approval_id: None,
            projection: Projection::default(),
            history_head: None,
            live_revisions: HashMap::new(),
            interests: Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        };
        assert!(matches!(
            watch.follow(&json!({"type":"snapshot","cursor":2,"records":[]})).as_slice(),
            [SourceEvent::HistoryBatch { messages, cursor, .. }]
                if messages.is_empty() && cursor.0 == "seq:2"
        ));
        assert!(matches!(
            watch
                .follow(&json!({"type":"event","event":{"type":"turn/start","seq":3,"data":{}}}))
                .as_slice(),
            [SourceEvent::RunPhaseChanged { running: true, .. }]
        ));
        assert!(watch
            .follow(&json!({"type":"event","event":{"type":"step/end","seq":3,"data":{}}}))
            .is_empty());
        for (seq, previous) in [(4, 2), (6, 4)] {
            let events = watch.follow(&json!({
                "type":"event",
                "event":{
                    "type":"user/message","seq":seq,
                    "data":{"id":format!("message-{seq}"),"role":"user","source":{"kind":"user","rpcId":format!("source-{seq}")},"content":[{"type":"text","text":"fixture"}]}
                }
            }));
            let [SourceEvent::HistoryBatch { from, cursor, .. }] = events.as_slice() else {
                panic!("one committed batch expected");
            };
            assert_eq!(*from, Some(HistoryCursor(format!("seq:{previous}"))));
            assert_eq!(cursor.0, format!("seq:{seq}"));
        }
    }

    #[test]
    fn snapshot_baseline_replays_the_active_assistant_stream() {
        let mut watch = Watch {
            id: "watch".into(),
            session: NativeSessionId("session".into()),
            scope: "scope".into(),
            approval_id: None,
            projection: Projection::default(),
            history_head: None,
            live_revisions: HashMap::new(),
            interests: Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        };
        let events = watch.follow(&json!({
            "type":"snapshot",
            "cursor":1,
            "records":[],
            "assistantStream":{
                "revision":4,
                "activeAttempt":{
                    "attemptId":"attempt",
                    "startedAfterSeq":0,
                    "turn":2,
                    "step":1,
                    "nextIndex":3,
                    "stream":[
                        {"type":"text-chunks","time0":1,"index":0,"dt":[1],"texts":["hel","lo"]},
                        {"type":"chunk","time":2,"chunk":{
                            "type":"block-end","index":0,"block":{"type":"text","text":"hello"}
                        }}
                    ]
                }
            }
        }));
        assert!(
            matches!(
                events.as_slice(),
                [
                    SourceEvent::HistoryBatch { .. },
                    SourceEvent::Live { attempt, update: whalerein_hub::LiveUpdate::Started { turn: 2, step: 1 }, .. },
                    SourceEvent::Live { update: whalerein_hub::LiveUpdate::Delta { block_id, kind: whalerein_hub::LiveBlockKind::Text, text }, .. },
                    SourceEvent::Live { update: whalerein_hub::LiveUpdate::Delta { text: second, .. }, .. },
                    SourceEvent::Live { update: whalerein_hub::LiveUpdate::Reset { block_id: reset_block, kind: whalerein_hub::LiveBlockKind::Text, text: reset_text }, .. },
                ] if attempt == "attempt"
                    && block_id == "text-0" && text == "hel"
                    && second == "lo"
                    && reset_block == "text-0" && reset_text == "hello"
            ),
            "baseline must replay started, accumulated deltas and the completed block: {events:?}"
        );
        // The baseline revision already includes every frame up to revision 4.
        assert!(watch
            .follow(&json!({
                "type":"assistant-stream",
                "frame":{"type":"chunk","attemptId":"attempt","revision":4,"index":3,
                    "chunk":{"type":"text-delta","index":0,"text":"duplicate"}}
            }))
            .is_empty());
        assert!(matches!(
            watch
                .follow(&json!({
                    "type":"assistant-stream",
                    "frame":{"type":"chunk","attemptId":"attempt","revision":5,"index":3,
                        "chunk":{"type":"text-delta","index":0,"text":"!"}}
                }))
                .as_slice(),
            [SourceEvent::Live {
                update: whalerein_hub::LiveUpdate::Delta { text, .. },
                ..
            }] if text == "!"
        ));
        // A snapshot without an active attempt replays no preview.
        assert!(matches!(
            watch
                .follow(&json!({
                    "type":"snapshot","cursor":2,"records":[],
                    "assistantStream":{"revision":6}
                }))
                .as_slice(),
            [SourceEvent::HistoryBatch { .. }]
        ));
    }

    #[test]
    fn interleaved_assistant_stream_preserves_live_order_and_committed_history() {
        let mut watch = Watch {
            id: "watch".into(),
            session: NativeSessionId("session".into()),
            scope: "scope".into(),
            approval_id: None,
            projection: Projection::default(),
            history_head: None,
            live_revisions: HashMap::new(),
            interests: Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        };
        let snapshot = json!({
            "type":"snapshot","cursor":1,"records":[{"event":{
                "type":"user/message","seq":1,
                "data":{"id":"m1","role":"user","source":{"kind":"user","rpcId":"original"},"content":[{"type":"text","text":"fixture"}]}
            }}]
        });
        assert!(matches!(
            watch.follow(&snapshot)[..],
            [SourceEvent::HistoryBatch { .. }]
        ));
        assert!(matches!(
            watch.follow(&json!({"type":"snapshot"}))[..],
            [SourceEvent::Gap { .. }]
        ));
        assert!(matches!(
            watch.follow(&json!({"type":"event"}))[..],
            [SourceEvent::Gap { .. }]
        ));
        let live = json!({
            "type":"assistant-stream",
            "frame":{"type":"start","attemptId":"attempt","turn":1,"step":1,"revision":1}
        });
        assert!(matches!(
            watch.follow(&live)[..],
            [SourceEvent::Live { .. }]
        ));
        assert!(watch.follow(&live).is_empty());
        assert!(watch
            .project(Notification {
                method: "session.event".into(),
                params: json!({"watch_id":"other", "session_id":"session", "event":snapshot}),
            })
            .is_empty());
        assert!(matches!(
            watch.project(Notification {
                method: "session.gap".into(),
                params: json!({"watch_id":"watch", "session_id":"session"}),
            })[..],
            [SourceEvent::Gap { .. }]
        ));
        assert!(matches!(
            watch.follow(&live)[..],
            [SourceEvent::Live { .. }]
        ));
    }

    #[tokio::test]
    async fn watch_lag_resets_history_head_and_live_revisions() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (client_io, server_io) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server_io);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                let req: Value = serde_json::from_str(&line).unwrap();
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "protocol_version": crate::protocol::PROTOCOL_VERSION,
                        "server_version": "0.1.0",
                        "profile": "default",
                        "profile_id": "p1",
                        "profile_dir": "/tmp/dsh",
                        "dsh_home": "/tmp/dsh",
                        "incarnation_id": "inc-1",
                        "capabilities": [],
                        "features": {
                            "live_text": true,
                            "live_reasoning": true,
                            "tool_activity": true,
                            "conversation_notices": true,
                            "attachments": true
                        }
                    }
                });
                let mut payload = serde_json::to_string(&resp).unwrap();
                payload.push('\n');
                let _ = write_half.write_all(payload.as_bytes()).await;
            }
            // Keep pipe open until client drops it.
            let _ = reader.read_line(&mut line).await;
        });

        let (rpc, _) = Transport::initialize(client_io).await.unwrap();
        let (notif_tx, notif_rx) = broadcast::channel(1);
        let (event_tx, mut event_rx) = mpsc::channel(16);
        let watch = Watch {
            id: "watch".into(),
            session: NativeSessionId("session".into()),
            scope: "scope".into(),
            approval_id: None,
            projection: Projection::default(),
            history_head: None,
            live_revisions: HashMap::new(),
            interests: Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        };
        let watch_task = tokio::spawn(watch.run(Arc::clone(&rpc), notif_rx, event_tx, Vec::new()));

        // Establish history_head = seq:1 and live_revisions["attempt"] = 5.
        notif_tx
            .send(Notification {
                method: "session.event".into(),
                params: json!({
                    "watch_id": "watch",
                    "session_id": "session",
                    "event": {"type": "snapshot", "cursor": 1, "records": []}
                }),
            })
            .unwrap();
        assert!(matches!(
            event_rx.recv().await,
            Some(SourceEvent::HistoryBatch { from: None, .. })
        ));
        notif_tx
            .send(Notification {
                method: "session.event".into(),
                params: json!({
                    "watch_id": "watch",
                    "session_id": "session",
                    "event": {
                        "type": "assistant-stream",
                        "frame": {"type": "start", "attemptId": "attempt", "turn": 1, "step": 1, "revision": 5}
                    }
                }),
            })
            .unwrap();
        assert!(matches!(
            event_rx.recv().await,
            Some(SourceEvent::Live { .. })
        ));

        // Overflow the capacity-1 broadcast channel so Watch::run sees RecvError::Lagged.
        for seq in 2..=4 {
            let _ = notif_tx.send(Notification {
                method: "session.event".into(),
                params: json!({
                    "watch_id": "watch",
                    "session_id": "session",
                    "event": {"type": "event", "event": {"type": "step/end", "seq": seq, "data": {}}}
                }),
            });
        }

        // First event after lag must be the overflow gap.
        let gap = event_rx.recv().await.expect("gap event");
        assert!(matches!(
            gap,
            SourceEvent::Gap { ref reason, .. } if reason == "app-server-watch-overflow"
        ));

        // Next committed event must have from: None (stale history_head must be cleared).
        notif_tx
            .send(Notification {
                method: "session.event".into(),
                params: json!({
                    "watch_id": "watch",
                    "session_id": "session",
                    "event": {
                        "type": "event",
                        "event": {
                            "type": "user/message",
                            "seq": 10,
                            "data": {
                                "id": "m10",
                                "role": "user",
                                "source": {"kind": "user", "rpcId": "rpc10"},
                                "content": [{"type": "text", "text": "after lag"}]
                            }
                        }
                    }
                }),
            })
            .unwrap();
        let batch = event_rx.recv().await.expect("batch after lag");
        match batch {
            SourceEvent::HistoryBatch { from, cursor, .. } => {
                assert_eq!(from, None, "history_head must be reset after broadcast lag");
                assert_eq!(cursor.0, "seq:10");
            }
            other => panic!("expected HistoryBatch, got {other:?}"),
        }

        // Lower revision live frame must not be dropped by stale live_revisions.
        notif_tx
            .send(Notification {
                method: "session.event".into(),
                params: json!({
                    "watch_id": "watch",
                    "session_id": "session",
                    "event": {
                        "type": "assistant-stream",
                        "frame": {"type": "start", "attemptId": "attempt", "turn": 1, "step": 1, "revision": 1}
                    }
                }),
            })
            .unwrap();
        let live = tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv())
            .await
            .expect("live frame must not be dropped after broadcast lag");
        assert!(matches!(live, Some(SourceEvent::Live { .. })));

        drop(event_rx);
        rpc.close();
        let _ = watch_task.await;
        let _ = server_task.await;
    }
}
