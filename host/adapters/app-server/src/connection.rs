//! Map Hub operations onto a single initialized App Server connection.

mod content;
mod history;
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
    ActivityEvent, AdapterError, AgentConnection, ApprovalRequest, CapabilitySet, Completeness,
    ComposerCommand, ComposerCommandKind, CreateRequest, CreatedSession, Decision, DeliveryMode,
    ExecutionOutcome, HistoryCursor, HistoryPage, InstanceIdentity, Interests,
    MessageReplyEvidence, ModelCatalog, ModelGroup, ModelOption, NativeAttachmentRef,
    NativeCommand, NativeSessionId, NativeTurnId, QuestionAnswer, QuestionOption, QuestionRequest,
    QueueEntry, QueueSnapshot, Receipt, RejectCode, RuntimeState, ScopeProof, SessionPage,
    SessionSummary, SourceAttachment, SourceAttachmentChunk, SourceEvent, TurnInput, WaitInput,
    WaitObservation, WaitReason, WaitState, WatchStream,
};

use whalerein_hub::question::{
    BatchAnswerItem, NativeQuestionBatch, NativeQuestionInventory, NativeQuestionPhase,
    QuestionInventoryStamp,
};

use crate::discovery::Instance;
use crate::protocol::{
    ApprovalItem, Initialize, Notification, QuestionItem, WireCommandList, WireHistoryBatch,
    WireHistoryReset, WireLiveChunk, WireLiveEnded, WireLiveStarted, WireModelCatalog,
    WireModelSelection, WireQueueChanged, WireQueuedItem, WireRunPhase, WireSessionList,
    WireSessionState, WireSessionSummary, WireSessionUpserted, WireWaitResult, WireWaitState,
    WireWaitStateReply, REMOTE_REF_CAPABILITY, STAGED_FILE_CAPABILITY,
};
use crate::spec::ProductSpec;
use crate::transport::{RpcFailure, Transport};

use content::queue_content_blocks;

type QueueUpdateLock = tokio::sync::Mutex<()>;

pub struct AppServerConnection {
    spec: &'static ProductSpec,
    identity: InstanceIdentity,
    capabilities: CapabilitySet,
    hello: Initialize,
    rpc: Arc<Transport>,
    attachments: Mutex<HashMap<String, Attachment>>,
    queue_updates: Mutex<HashMap<String, Weak<QueueUpdateLock>>>,
    /// Single connection-wide `approval.subscribe({})` subscription ID shared
    /// by all foreground watches and the background activity stream so watch
    /// fan-out never exhausts App Server's per-client approval subscription cap.
    approval_subscription: tokio::sync::Mutex<Option<String>>,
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

impl Drop for AppServerConnection {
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

/// Bound on the best-effort `attachment.close` sent to return a plugin handle
/// whose post-open validation failed.
const ATTACHMENT_CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);
/// Delay between cleanup retries while the local request table is saturated.
const ATTACHMENT_CLEANUP_RETRY: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, PartialEq, Eq)]
enum AttachmentCleanup {
    /// The close was answered, refused definitely, or the transport closed
    /// (which releases every plugin-side handle for the connection).
    Done,
    /// Local saturation or the deadline prevented delivery; a later attempt
    /// may still release the handle.
    Retry,
}

/// Sends `attachment.close` until `deadline`, retrying only local request-table
/// saturation. The close is idempotent on the plugin side.
async fn close_attachment_until(
    rpc: &Transport,
    params: &Value,
    deadline: tokio::time::Instant,
) -> AttachmentCleanup {
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return AttachmentCleanup::Retry;
        }
        match tokio::time::timeout(remaining, rpc.request("attachment.close", params.clone())).await
        {
            Ok(Ok(_)) | Ok(Err(RpcFailure::Closed | RpcFailure::Blocked)) => {
                return AttachmentCleanup::Done;
            }
            Ok(Err(RpcFailure::Busy)) => {
                // The handler that failed validation is unwinding while the
                // table may still be full; retry briefly before its deadline.
                if remaining <= ATTACHMENT_CLEANUP_RETRY {
                    return AttachmentCleanup::Retry;
                }
                tokio::time::sleep(ATTACHMENT_CLEANUP_RETRY).await;
            }
            Ok(Err(_)) => return AttachmentCleanup::Done,
            Err(_) => return AttachmentCleanup::Retry,
        }
    }
}

/// Owns one plugin-side attachment handle between `attachment.open` and its
/// successful handoff into the connection's handle table. An early return,
/// validation failure, or cancelled caller drops an armed guard, which sends
/// `attachment.close` so a rejected open does not consume one of the plugin's
/// four connection-scoped handles until its TTL expires.
struct PendingAttachment {
    rpc: Arc<Transport>,
    handle: String,
    armed: bool,
}

impl PendingAttachment {
    fn new(rpc: Arc<Transport>, reply: &Value) -> Self {
        let handle = reply
            .get("handle")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let armed = !handle.is_empty();
        Self { rpc, handle, armed }
    }

    fn close_params(&self) -> Value {
        json!({"handle": self.handle, "cancel": true})
    }

    /// Best-effort close of a handle that will not be handed to the caller.
    /// The explicit await keeps the common validation-error path ordered; if
    /// the caller is cancelled during it, or the bounded close times out, the
    /// still-armed guard schedules another bounded attempt from `Drop`.
    async fn release(mut self) {
        if self.handle.is_empty() {
            self.armed = false;
            return;
        }
        let deadline = tokio::time::Instant::now() + ATTACHMENT_CLEANUP_TIMEOUT;
        let outcome = close_attachment_until(&self.rpc, &self.close_params(), deadline).await;
        // A completed close (ok or a definite peer error) needs no retry. On
        // timeout or sustained local saturation the plugin may still hold the
        // read, so keep the guard armed for its drop fallback.
        if outcome == AttachmentCleanup::Done {
            self.armed = false;
        }
    }

    /// Hands the handle to the caller's table; no close may be sent after this.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingAttachment {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let rpc = Arc::clone(&self.rpc);
        let params = self.close_params();
        let deadline = tokio::time::Instant::now() + ATTACHMENT_CLEANUP_TIMEOUT;
        runtime.spawn(async move {
            let _ = close_attachment_until(&rpc, &params, deadline).await;
        });
    }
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
    #[serde(default)]
    running: Option<bool>,
}

#[derive(Deserialize)]
struct QuestionList {
    stamp: Option<QuestionInventoryStamp>,
    availability: String,
    items: Vec<QuestionItem>,
}

impl AppServerConnection {
    pub(crate) fn new(
        spec: &'static ProductSpec,
        identity: InstanceIdentity,
        capabilities: CapabilitySet,
        instance: Instance,
    ) -> Self {
        Self {
            spec,
            identity,
            capabilities,
            hello: instance.hello,
            rpc: instance.rpc,
            attachments: Mutex::new(HashMap::new()),
            queue_updates: Mutex::default(),
            approval_subscription: tokio::sync::Mutex::new(None),
        }
    }

    /// Ensure the single connection-wide wildcard `approval.subscribe({})` is
    /// active and return `(subscription_id, pending_for_session)`.
    async fn ensure_approval_subscription(
        &self,
        session: Option<&NativeSessionId>,
    ) -> Result<(String, Vec<ApprovalItem>), AdapterError> {
        let existing = {
            let mut guard = self.approval_subscription.lock().await;
            if let Some(id) = guard.as_ref() {
                Some(id.clone())
            } else {
                let reply: Value = self.call("approval.subscribe", json!({})).await?;
                let id = required_str(&reply, "subscription_id")?.to_owned();
                let all_pending: Vec<ApprovalItem> =
                    decode("approval.subscribe", reply["pending"].clone())?;
                *guard = Some(id.clone());
                let pending = match session {
                    Some(target) => all_pending
                        .into_iter()
                        .filter(|item| item.session_id == target.0)
                        .collect(),
                    None => all_pending,
                };
                return Ok((id, pending));
            }
        };
        let id = existing.expect("checked Some above");
        let pending = match session {
            Some(target) if self.hello.supports("approval.list") => {
                let reply: Value = self
                    .call("approval.list", session_filter(Some(target)))
                    .await?;
                decode("approval.list", reply["items"].clone())?
            }
            _ => Vec::new(),
        };
        Ok((id, pending))
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcFailure> {
        if crate::bulk::supports(self.spec, &self.hello, method) {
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
            return Err(reject(
                RejectCode::Unsupported,
                "App Server lacks this capability",
            ));
        }
        let params = if self.spec.fenced_methods.contains(&method) {
            self.fenced(params)
        } else {
            params
        };
        self.request(method, params)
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
                "App Server question inventory is unavailable".into(),
            )),
        }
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
            let timeout_ms = u32::try_from(remaining.as_millis())
                .unwrap_or(u32::MAX)
                .max(1);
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
            // The plugin owns the complete pending-input set (native wait state
            // plus App Server broker approvals/questions), so the normalized
            // state is authoritative.
            let state = project_wait_state(response.state);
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
        // and its guarded update. A separate App Server client can still invalidate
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
        .map_err(|_| AdapterError::Protocol(format!("invalid App Server {method} result")))
}

fn session_filter(session: Option<&NativeSessionId>) -> Value {
    session.map_or_else(|| json!({}), |session| json!({"session_id": session.0}))
}

fn required_str<'a>(value: &'a Value, field: &str) -> Result<&'a str, AdapterError> {
    value[field]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AdapterError::Protocol(format!("missing App Server {field}")))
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
/// must keep. App Server only emits these codes for rejections that prove the write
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
            // A server limit rejection during create may follow a native write;
            // keep create uncertain just like unavailable/internal errors.
            -32013 => AdapterError::Protocol(RpcFailure::Remote(remote).to_string()),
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
                _ => return uncertain("App Server did not prove the mutation outcome"),
            };
            reject(code, "App Server rejected the mutation")
        }
        RpcFailure::Blocked => reject(
            RejectCode::ScopeDenied,
            "App Server installation needs repair or a restart",
        ),
        RpcFailure::FrameLimit => reject(
            RejectCode::InvalidRequest,
            "request exceeds the App Server frame limit",
        ),
        RpcFailure::Busy => reject(RejectCode::Busy, "too many active App Server requests"),
        _ => uncertain("App Server closed or timed out before confirming the mutation"),
    }
}

fn command_outcome(value: &Value, receipt: String) -> ExecutionOutcome {
    match value["outcome"].as_str() {
        Some("accepted" | "confirmed" | "cancelled") => confirm(receipt),
        Some("rejected" | "already_resolved") => reject(
            RejectCode::Conflict,
            "App Server did not accept the mutation",
        ),
        Some("expired") => reject(RejectCode::Expired, "App Server mutation expired"),
        _ => uncertain("App Server did not confirm the mutation outcome"),
    }
}

#[async_trait]
impl AgentConnection for AppServerConnection {
    fn identity(&self) -> &InstanceIdentity {
        &self.identity
    }

    fn capabilities(&self) -> &CapabilitySet {
        &self.capabilities
    }

    fn is_closed(&self) -> bool {
        self.rpc.is_closed()
    }

    async fn probe_live(&self) -> bool {
        // `ping` closes the transport only on proven death. Saturation
        // (`Busy`, peer `-32013`, or a probe queued behind outstanding calls)
        // is inconclusive and leaves the connection open. Registry
        // reconciliation drops an instance whose probe returns false, so a
        // healthy busy connection must stay attached and be retried on the
        // next pass; only a closed or definitely failed peer reports false.
        if self.rpc.is_closed() {
            return false;
        }
        self.rpc.ping(&self.identity.incarnation).await || !self.rpc.is_closed()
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
        // The plugin owns the native-event correlation; the adapter only reads
        // the normalized evidence it publishes.
        self.call(
            "session.message_reply",
            json!({
                "session_id": session.0,
                "submitted_message_id": submitted_message_id,
            }),
        )
        .await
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
        // The source states the phase; the adapter never re-derives it so a
        // product can distinguish states that `running`/`active` alone cannot.
        if state.running && !state.active {
            return Err(AdapterError::Protocol(
                "invalid App Server session state".into(),
            ));
        }
        let phase = match state.phase.as_str() {
            "running" | "idle" | "inactive" => state.phase,
            _ => {
                return Err(AdapterError::Protocol(
                    "invalid App Server session phase".into(),
                ))
            }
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
            phase,
            turn: state.turn_id.map(NativeTurnId),
            selected_model,
            selected_effort,
            model_read,
        })
    }

    async fn read_wait_state(&self, session: &NativeSessionId) -> Result<WaitState, AdapterError> {
        let response: WireWaitStateReply = self
            .call("session.wait_state", session_filter(Some(session)))
            .await?;
        Ok(project_wait_state(response.state))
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
            registration: self.identity.registration.clone(),
            approval_id: None,
            interests,
        };
        let mut pending = Vec::new();
        if interests.approvals && self.hello.supports("approval.subscribe") {
            match self.ensure_approval_subscription(Some(session)).await {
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

    async fn watch_activity(&self) -> Result<mpsc::Receiver<ActivityEvent>, AdapterError> {
        if !self.hello.supports("session.watch_activity") {
            return Err(AdapterError::Unsupported);
        }
        let mut notifications = self.rpc.notifications();
        let reply: Value = self.call("session.watch_activity", json!({})).await?;
        let watch_id = required_str(&reply, "watch_id")?.to_owned();
        let approval_id = if self.hello.supports("approval.subscribe") {
            match self.ensure_approval_subscription(None).await {
                Ok((id, _)) => Some(id),
                Err(error) => {
                    let _ = self
                        .rpc
                        .request("session.unwatch_activity", json!({"watch_id": watch_id}))
                        .await;
                    return Err(error);
                }
            }
        } else {
            None
        };
        let (sender, receiver) = mpsc::channel(256);
        let rpc = Arc::clone(&self.rpc);
        let spec = self.spec;
        tokio::spawn(async move {
            let mut closed = rpc.closed();
            loop {
                let next = tokio::select! {
                    _ = sender.closed() => break,
                    _ = closed.wait_for(|closed| *closed) => break,
                    notification = notifications.recv() => notification,
                };
                let event = match next {
                    Ok(notification) => project_activity_notification(
                        spec,
                        &watch_id,
                        approval_id.as_deref(),
                        notification,
                    ),
                    Err(broadcast::error::RecvError::Lagged(_)) => Some(ActivityEvent::Gap {
                        reason: "app-server-activity-overflow".into(),
                    }),
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                if let Some(event) = event {
                    if sender.send(event).await.is_err() {
                        break;
                    }
                }
            }
            if !rpc.is_closed() {
                let _ = rpc
                    .request("session.unwatch_activity", json!({"watch_id": watch_id}))
                    .await;
            }
        });
        Ok(receiver)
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
        let mut running = if self.hello.supports("session.wait_state") {
            // The normalized wait state reports whether the native inbox is
            // observable at all. A cold session has no observable queue, so
            // preserve that distinction without loading the session.
            let reply: WireWaitStateReply = self
                .call("session.wait_state", session_filter(Some(session)))
                .await?;
            if !reply.state.queue_available {
                return Ok(QueueSnapshot {
                    available: false,
                    running: reply.state.running,
                    entries: Vec::new(),
                });
            }
            reply.state.running
        } else if self.hello.supports("session.state") {
            let result: Value = self.call("session.state", params.clone()).await?;
            let state: WireSessionState = decode("session.state", result["state"].clone())?;
            state.running
        } else {
            false
        };
        let queue: Queue = self.call("queue.read", params).await?;
        if let Some(reported) = queue.running {
            running = reported;
        }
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
        let invalid = || AdapterError::Protocol("invalid App Server question inventory".into());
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
            _ => uncertain("App Server did not confirm the requested question answer"),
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
            _ => uncertain("App Server did not confirm the requested question cancellation"),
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
                if !request_id.is_empty() && request_id.len() <= 128 {
                    params["client_request_id"] = json!(request_id);
                }
                let (text, images, files, remote_refs) = match input {
                    TurnInput::Text(text) => (text, Vec::new(), Vec::new(), Vec::new()),
                    TurnInput::Steer { turn, text } => {
                        params["mode"] = json!("steer");
                        params["expected_turn"] = json!(turn.0);
                        (text, Vec::new(), Vec::new(), Vec::new())
                    }
                    TurnInput::WithImages { text, images } => {
                        (text, images, Vec::new(), Vec::new())
                    }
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
                        (text, images, Vec::new(), Vec::new())
                    }
                    TurnInput::Content {
                        text,
                        images,
                        files,
                        remote_refs,
                        mode,
                    } => {
                        if mode == DeliveryMode::StartIfIdle
                            && self.session_state(&session).await?.running
                        {
                            return Ok(reject(
                                RejectCode::Conflict,
                                "session already has a running turn",
                            ));
                        }
                        if mode == DeliveryMode::Steer {
                            params["mode"] = json!("steer");
                        }
                        (text, images, files, remote_refs)
                    }
                };
                params["content"] = json!(text);
                let mut attachments: Vec<Value> = images
                    .into_iter()
                    .map(|image| {
                        json!({
                            "type": "image", "mediaType": image.media_type, "name": image.name,
                            "data": STANDARD.encode(image.data),
                        })
                    })
                    .collect();
                // Additive, capability-gated parts: a product that does not
                // advertise the token must reject the whole submission instead
                // of silently dropping content.
                if !files.is_empty() {
                    if !self.hello.supports(STAGED_FILE_CAPABILITY) {
                        return Ok(reject(
                            RejectCode::Unsupported,
                            "App Server does not accept staged_file content parts",
                        ));
                    }
                    attachments.extend(files.into_iter().map(|file| {
                        json!({
                            "type": "staged_file", "path": file.path,
                            "mediaType": file.media_type, "name": file.name,
                        })
                    }));
                }
                if !remote_refs.is_empty() {
                    if !self.hello.supports(REMOTE_REF_CAPABILITY) {
                        return Ok(reject(
                            RejectCode::Unsupported,
                            "App Server does not accept remote_ref content parts",
                        ));
                    }
                    attachments.extend(remote_refs.into_iter().map(|remote| {
                        json!({
                            "type": "remote_ref", "path": remote.path,
                            "kind": match remote.kind {
                                whalerein_hub::RemotePathKind::File => "file",
                                whalerein_hub::RemotePathKind::Directory => "directory",
                            },
                        })
                    }));
                }
                if !attachments.is_empty() {
                    params["attachments"] = Value::Array(attachments);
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
                Err(_) => uncertain("App Server did not identify the resulting fork"),
            },
            "model.select" => {
                match decode::<WireModelSelection>("model.select", value["selected"].clone()) {
                    Ok(selected) => {
                        let (Ok(scope), Ok(persistence)) = (
                            required_str(&value, "effect_scope"),
                            required_str(&value, "default_persistence"),
                        ) else {
                            return Ok(uncertain(
                                "App Server did not describe the selection effect",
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
                    Err(_) => uncertain("App Server did not report the selected model"),
                }
            }
            "session.send" => {
                let mut outcome = command_outcome(&value, receipt);
                if let ExecutionOutcome::Confirmed(ref mut confirmed) = outcome {
                    if let Some(message_id) =
                        value["message_id"].as_str().filter(|id| !id.is_empty())
                    {
                        confirmed.message_id = Some(message_id.to_owned());
                    }
                }
                outcome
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
                "App Server approval receipt did not match the submitted decision",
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
                "App Server question was already resolved",
            ));
        };
        if batch.guard != request.native_guard || batch.version != request.version {
            return Ok(reject(
                RejectCode::StaleTarget,
                "App Server question changed",
            ));
        }
        if !batch
            .questions
            .iter()
            .any(|question| question.id == item_id)
        {
            return Ok(reject(
                RejectCode::NotFound,
                "App Server question item is unavailable",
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
        if !self.hello.supports("attachment.open") {
            return Err(AdapterError::Unsupported);
        }
        let raw = self
            .request(
                "attachment.open",
                json!({
                    "session_id": session.0, "attachment_ref": native,
                }),
            )
            .await
            .map_err(AdapterError::from)?;
        // The plugin allocates a handle as soon as `attachment.open` succeeds.
        // From here on every non-success path must close it again.
        let mut pending = PendingAttachment::new(Arc::clone(&self.rpc), &raw);
        let opened: OpenAttachment = match serde_json::from_value(raw) {
            Ok(opened) => opened,
            Err(_) => {
                // Required metadata is missing or malformed, but the reply may
                // still name the handle the plugin already opened.
                pending.release().await;
                return Err(AdapterError::Protocol(
                    "invalid App Server attachment.open result".into(),
                ));
            }
        };
        let now = now_ms();
        let invalid = {
            let mut attachments = self
                .attachments
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            attachments.retain(|_, entry| entry.deadline > now);
            let invalid = opened.handle.is_empty()
                || opened.max_chunk_bytes == 0
                || opened.expires_at_unix_ms <= now
                || attachments.len() >= 64;
            if !invalid {
                attachments.insert(
                    opened.handle.clone(),
                    Attachment {
                        size: opened.size,
                        deadline: opened.expires_at_unix_ms,
                        max_chunk: opened.max_chunk_bytes.min(4 * 1024 * 1024),
                    },
                );
            }
            invalid
        };
        if invalid {
            pending.release().await;
            return Err(AdapterError::Protocol(
                "App Server returned an invalid attachment handle".into(),
            ));
        }
        pending.disarm();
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
                    "App Server attachment handle is unavailable or expired".into(),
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
        let data = STANDARD.decode(chunk.data_base64).map_err(|_| {
            AdapterError::Protocol("App Server attachment chunk is not base64".into())
        })?;
        let sha256 = chunk.sha256_hex.map(hex::decode).transpose().map_err(|_| {
            AdapterError::Protocol("App Server attachment checksum is invalid".into())
        })?;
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
                "App Server attachment chunk bounds are invalid".into(),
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

    async fn composer_commands(
        &self,
        session: Option<&NativeSessionId>,
    ) -> Result<Vec<ComposerCommand>, AdapterError> {
        // The product binds this method only when it can prove its own catalog;
        // an unadvertised method means the Hub advertises no `composer_commands`
        // capability instead of receiving fabricated entries.
        let list: WireCommandList = self.call("commands.list", session_filter(session)).await?;
        let mut seen = std::collections::HashSet::new();
        let mut commands = Vec::with_capacity(list.entries.len());
        for entry in list.entries {
            if entry.id.is_empty() || entry.trigger_name.is_empty() {
                return Err(AdapterError::Protocol(
                    "App Server command catalog entry is missing an id or trigger name".into(),
                ));
            }
            if !seen.insert(entry.id.clone()) {
                return Err(AdapterError::Protocol(
                    "App Server command catalog repeats an entry id".into(),
                ));
            }
            let kind = match entry.kind.as_str() {
                "command" => ComposerCommandKind::Command,
                "skill" => ComposerCommandKind::Skill,
                _ => {
                    return Err(AdapterError::Protocol(
                        "App Server command catalog has an unknown entry kind".into(),
                    ))
                }
            };
            commands.push(ComposerCommand {
                id: entry.id,
                trigger_name: entry.trigger_name,
                description: entry.description,
                kind,
                instant: entry.instant,
            });
        }
        Ok(commands)
    }
}

impl AppServerConnection {
    fn summary(&self, row: WireSessionSummary) -> SessionSummary {
        session_summary(row, &self.identity.registration, "session.list")
    }
}

/// Project one normalized inventory row into the Hub session summary.
fn session_summary(row: WireSessionSummary, registration: &str, evidence: &str) -> SessionSummary {
    let title = if row.title.is_empty() {
        row.session_id.clone()
    } else {
        row.title
    };
    SessionSummary {
        native_id: NativeSessionId(row.session_id),
        title,
        cwd: row.cwd,
        updated_at_unix_ms: row.updated_at_unix_ms,
        scope: ScopeProof {
            store_id: Some(registration.to_owned()),
            proved_membership: true,
            evidence: evidence.into(),
        },
        verified_target: true,
        running: row.running,
        queued_prompts: row.queued_prompts,
        archived: row.archived,
        needs_confirmation: row.needs_confirmation,
    }
}

/// Project one normalized wait state into the Hub wait-state shape.
fn project_wait_state(state: WireWaitState) -> WaitState {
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
    WaitState {
        active: state.active,
        running: state.running,
        queue_available: state.queue_available,
        pending_input,
    }
}

fn project_activity_notification(
    spec: &ProductSpec,
    watch_id: &str,
    approval_id: Option<&str>,
    notification: Notification,
) -> Option<ActivityEvent> {
    let params = notification.params;
    match notification.method.as_str() {
        channel
            if channel == spec.activity_channel
                && params["watch_id"].as_str() == Some(watch_id) =>
        {
            let session_id = params["session_id"].as_str().filter(|id| !id.is_empty())?;
            let session = NativeSessionId(session_id.to_owned());
            match params["kind"].as_str() {
                Some("turn_started") => Some(ActivityEvent::RunPhaseChanged {
                    session,
                    running: true,
                }),
                Some("turn_ended") => Some(ActivityEvent::TurnEnded {
                    session,
                    committed: params["committed"].as_bool().unwrap_or(false),
                }),
                Some("questions_changed") => Some(ActivityEvent::AttentionChanged { session }),
                _ => None,
            }
        }
        "approval.changed"
            if approval_id.is_some() && params["subscription_id"].as_str() == approval_id =>
        {
            match params["kind"].as_str() {
                Some("asked" | "resolved" | "cancelled" | "expired") => {
                    match params["approval"]["session_id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                    {
                        Some(session_id) => Some(ActivityEvent::AttentionChanged {
                            session: NativeSessionId(session_id.to_owned()),
                        }),
                        None => Some(ActivityEvent::AttentionChangedAll),
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

pub(crate) struct Watch {
    pub(crate) id: String,
    pub(crate) session: NativeSessionId,
    pub(crate) scope: String,
    pub(crate) registration: String,
    pub(crate) approval_id: Option<String>,
    pub(crate) interests: Interests,
}

fn history_cursor(sequence: i64) -> HistoryCursor {
    HistoryCursor(format!("seq:{sequence}"))
}

impl Watch {
    pub(crate) async fn run(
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
                    // A dropped notification can hide committed history and live
                    // updates for this watch; fail closed so the client re-baselines.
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
        if !rpc.is_closed() {
            let _ = rpc
                .request("session.unwatch", json!({"watch_id": self.id}))
                .await;
        }
    }

    fn project(&mut self, notification: Notification) -> Vec<SourceEvent> {
        let method = notification.method.as_str();
        let params = notification.params;
        // Every RFC v1 watch notification names its watch and session. A
        // mismatch belongs to another subscription or connection and is ignored
        // rather than reported as a gap.
        let scoped = self.matches(&params);
        let conversation = scoped && self.interests.conversation;
        match method {
            "approval.changed" => self.approval_changed(&params),
            "questions.changed" if scoped && self.interests.questions => {
                vec![SourceEvent::QuestionsChanged {
                    session: self.session.clone(),
                }]
            }
            "session.gap" if scoped => {
                let reason = params["reason"]
                    .as_str()
                    .filter(|reason| !reason.is_empty())
                    .unwrap_or("app-server-watch-gap");
                vec![self.gap(reason)]
            }
            "history.reset" if conversation => {
                match serde_json::from_value::<WireHistoryReset>(params) {
                    Ok(reset) => vec![SourceEvent::HistoryReset {
                        session: self.session.clone(),
                        reason: reset.reason,
                    }],
                    Err(_) => vec![self.gap("invalid-history-reset")],
                }
            }
            "history.batch" if conversation => self.history_batch(params),
            "live.started" if conversation => self.live_started(params),
            "live.delta" | "live.reset" if conversation => self.live_chunk(method, params),
            "live.ended" if conversation => self.live_ended(params),
            "run_phase" if conversation => match serde_json::from_value::<WireRunPhase>(params) {
                Ok(phase) => vec![SourceEvent::RunPhaseChanged {
                    session: self.session.clone(),
                    running: phase.running,
                }],
                Err(_) => vec![self.gap("invalid-run-phase")],
            },
            "session.upserted"
                if conversation
                    || (self.interests.conversation
                        && params.get("watch_id").is_none()
                        && params["session"]["session_id"].as_str()
                            == Some(self.session.0.as_str())) =>
            {
                match serde_json::from_value::<WireSessionUpserted>(params) {
                    Ok(upserted) => vec![SourceEvent::SessionUpserted(session_summary(
                        upserted.session,
                        &self.registration,
                        "session.upserted",
                    ))],
                    Err(_) => vec![self.gap("invalid-session-event")],
                }
            }
            "session.withdrawn"
                if conversation
                    || (self.interests.conversation
                        && params.get("watch_id").is_none()
                        && params["session_id"].as_str() == Some(self.session.0.as_str())) =>
            {
                match params["session_id"].as_str().filter(|id| !id.is_empty()) {
                    Some(session_id) => vec![SourceEvent::SessionWithdrawn {
                        native_id: NativeSessionId(session_id.to_owned()),
                    }],
                    None => vec![self.gap("invalid-session-event")],
                }
            }
            "queue.changed"
                if conversation
                    || (self.interests.conversation
                        && params.get("watch_id").is_none()
                        && params["session_id"].as_str() == Some(self.session.0.as_str())) =>
            {
                match serde_json::from_value::<WireQueueChanged>(params) {
                    Ok(changed) => vec![SourceEvent::QueueChanged {
                        session: self.session.clone(),
                        entries: queue_entries(changed.entries, false),
                    }],
                    Err(_) => vec![self.gap("invalid-queue-event")],
                }
            }
            _ => Vec::new(),
        }
    }

    fn matches(&self, params: &Value) -> bool {
        params["watch_id"] == self.id && params["session_id"] == self.session.0
    }

    fn approval_changed(&self, params: &Value) -> Vec<SourceEvent> {
        if self.approval_id.is_none()
            || self.approval_id.as_deref() != params["subscription_id"].as_str()
        {
            return Vec::new();
        }
        let Ok(item) = serde_json::from_value::<ApprovalItem>(params["approval"].clone()) else {
            return vec![self.gap("invalid-approval-event")];
        };
        if item.session_id != self.session.0 {
            return Vec::new();
        }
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

    fn history_batch(&self, params: Value) -> Vec<SourceEvent> {
        match serde_json::from_value::<WireHistoryBatch>(params) {
            Ok(batch) => vec![SourceEvent::HistoryBatch {
                session: self.session.clone(),
                from: batch.from.map(HistoryCursor),
                messages: batch.messages.into_iter().map(Into::into).collect(),
                cursor: HistoryCursor(batch.cursor),
            }],
            Err(_) => vec![self.gap("invalid-history-batch")],
        }
    }

    fn live_started(&self, params: Value) -> Vec<SourceEvent> {
        match serde_json::from_value::<WireLiveStarted>(params) {
            Ok(started) if !started.attempt.is_empty() => self.live(
                started.attempt,
                whalerein_hub::LiveUpdate::Started {
                    turn: started.turn,
                    step: started.step,
                },
            ),
            _ => vec![self.gap("invalid-live-event")],
        }
    }

    fn live_chunk(&self, method: &str, params: Value) -> Vec<SourceEvent> {
        let Ok(chunk) = serde_json::from_value::<WireLiveChunk>(params) else {
            return vec![self.gap("invalid-live-event")];
        };
        if chunk.attempt.is_empty() {
            return vec![self.gap("invalid-live-event")];
        }
        // `LiveBlockKind` uses the same snake_case spellings as the wire.
        let Ok(kind) =
            serde_json::from_value::<whalerein_hub::LiveBlockKind>(Value::String(chunk.kind))
        else {
            return vec![self.gap("invalid-live-event")];
        };
        let update = if method == "live.reset" {
            whalerein_hub::LiveUpdate::Reset {
                block_id: chunk.block_id,
                kind,
                text: chunk.text,
            }
        } else {
            whalerein_hub::LiveUpdate::Delta {
                block_id: chunk.block_id,
                kind,
                text: chunk.text,
            }
        };
        self.live(chunk.attempt, update)
    }

    fn live_ended(&self, params: Value) -> Vec<SourceEvent> {
        match serde_json::from_value::<WireLiveEnded>(params) {
            Ok(ended) if !ended.attempt.is_empty() => self.live(
                ended.attempt,
                whalerein_hub::LiveUpdate::Ended {
                    committed: ended.committed,
                    committed_seq: ended.committed_seq,
                },
            ),
            _ => vec![self.gap("invalid-live-event")],
        }
    }

    fn live(&self, attempt: String, update: whalerein_hub::LiveUpdate) -> Vec<SourceEvent> {
        vec![SourceEvent::Live {
            session: self.session.clone(),
            attempt,
            update,
        }]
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
            (-32013, RejectCode::Busy),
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
        for rpc in [-32012, -32603] {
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

    fn test_watch(interests: Interests) -> Watch {
        Watch {
            id: "watch".into(),
            session: NativeSessionId("session".into()),
            scope: "scope".into(),
            registration: "registration".into(),
            approval_id: Some("approvals".into()),
            interests,
        }
    }

    fn notification(method: &str, params: Value) -> Notification {
        Notification {
            method: method.into(),
            params,
        }
    }

    fn approval_json() -> Value {
        json!({
            "approval_id": "permission", "session_id": "session", "tool_name": "fixture",
            "call_id": "call", "reason": "fixture", "guard": "guard-v1", "version": 1,
            "created_at_unix_ms": 1, "expires_at_unix_ms": 9_999_999_999_999i64,
        })
    }

    fn message(id: &str) -> Value {
        json!({
            "message_id": id, "role": "assistant", "authored_at_unix_ms": 5,
            "text": "fixture", "delivery_id": "d1",
            "blocks": [{"type": "text", "text": "fixture"}],
        })
    }

    #[test]
    fn normalized_watch_notifications_decode_into_source_events() {
        let mut watch = test_watch(Interests {
            conversation: true,
            questions: true,
            approvals: true,
        });

        let events = watch.project(notification(
            "history.batch",
            json!({
                "watch_id": "watch", "session_id": "session", "cursor": "seq:3",
                "from": "seq:2", "messages": [message("m3")],
            }),
        ));
        let [SourceEvent::HistoryBatch {
            from,
            messages,
            cursor,
            ..
        }] = events.as_slice()
        else {
            panic!("expected one history batch, got {events:?}");
        };
        assert_eq!(from, &Some(HistoryCursor("seq:2".into())));
        assert_eq!(cursor.0, "seq:3");
        assert_eq!(messages[0].message_id, "m3");
        assert_eq!(messages[0].text, "fixture");

        // A batch without a `from` member continues from nothing (fresh baseline).
        assert!(matches!(
            watch
                .project(notification(
                    "history.batch",
                    json!({
                        "watch_id": "watch", "session_id": "session", "cursor": "seq:4",
                        "messages": [],
                    }),
                ))
                .as_slice(),
            [SourceEvent::HistoryBatch { from: None, cursor, .. }] if cursor.0 == "seq:4"
        ));

        let events = watch.project(notification(
            "live.started",
            json!({
                "watch_id": "watch", "session_id": "session",
                "attempt": "attempt-1", "turn": 2, "step": 1,
            }),
        ));
        assert!(matches!(
            events.as_slice(),
            [SourceEvent::Live {
                attempt,
                update: whalerein_hub::LiveUpdate::Started { turn: 2, step: 1 },
                ..
            }] if attempt == "attempt-1"
        ));

        for (method, update) in [
            (
                "live.delta",
                whalerein_hub::LiveUpdate::Delta {
                    block_id: "text-0".into(),
                    kind: whalerein_hub::LiveBlockKind::Text,
                    text: "he".into(),
                },
            ),
            (
                "live.reset",
                whalerein_hub::LiveUpdate::Reset {
                    block_id: "reasoning-0".into(),
                    kind: whalerein_hub::LiveBlockKind::Reasoning,
                    text: "whole".into(),
                },
            ),
        ] {
            let events = watch.project(notification(
                method,
                json!({
                    "watch_id": "watch", "session_id": "session", "attempt": "attempt-1",
                    "block_id": update_block_id(&update), "kind": update_kind(&update),
                    "text": update_text(&update),
                }),
            ));
            assert_eq!(events.len(), 1);
            assert!(matches!(
                &events[0],
                SourceEvent::Live { update: seen, .. } if *seen == update
            ));
        }

        assert!(matches!(
            watch
                .project(notification(
                    "live.ended",
                    json!({
                        "watch_id": "watch", "session_id": "session", "attempt": "attempt-1",
                        "committed": true, "committed_seq": 9,
                    }),
                ))
                .as_slice(),
            [SourceEvent::Live {
                update: whalerein_hub::LiveUpdate::Ended {
                    committed: true,
                    committed_seq: Some(9)
                },
                ..
            }]
        ));

        assert!(matches!(
            watch
                .project(notification(
                    "run_phase",
                    json!({"watch_id": "watch", "session_id": "session", "running": false}),
                ))
                .as_slice(),
            [SourceEvent::RunPhaseChanged { running: false, .. }]
        ));

        assert!(matches!(
            watch
                .project(notification(
                    "history.reset",
                    json!({"watch_id": "watch", "session_id": "session", "reason": "lost"}),
                ))
                .as_slice(),
            [SourceEvent::HistoryReset { reason, .. }] if reason == "lost"
        ));

        assert!(matches!(
            watch
                .project(notification(
                    "questions.changed",
                    json!({"watch_id": "watch", "session_id": "session"}),
                ))
                .as_slice(),
            [SourceEvent::QuestionsChanged { .. }]
        ));

        // `session.gap` reports the scoped gap with the source's own reason.
        assert!(matches!(
            watch
                .project(notification(
                    "session.gap",
                    json!({"watch_id": "watch", "session_id": "session", "reason": "overflow"}),
                ))
                .as_slice(),
            [SourceEvent::Gap { scope, reason }] if scope == "scope" && reason == "overflow"
        ));
        assert!(matches!(
            watch
                .project(notification(
                    "session.gap",
                    json!({"watch_id": "watch", "session_id": "session"}),
                ))
                .as_slice(),
            [SourceEvent::Gap { reason, .. }] if reason == "app-server-watch-gap"
        ));
    }

    fn update_block_id(update: &whalerein_hub::LiveUpdate) -> &str {
        match update {
            whalerein_hub::LiveUpdate::Delta { block_id, .. }
            | whalerein_hub::LiveUpdate::Reset { block_id, .. } => block_id,
            _ => "",
        }
    }

    fn update_kind(update: &whalerein_hub::LiveUpdate) -> &'static str {
        match update {
            whalerein_hub::LiveUpdate::Delta { kind, .. }
            | whalerein_hub::LiveUpdate::Reset { kind, .. } => match kind {
                whalerein_hub::LiveBlockKind::Text => "text",
                whalerein_hub::LiveBlockKind::Reasoning => "reasoning",
            },
            _ => "",
        }
    }

    fn update_text(update: &whalerein_hub::LiveUpdate) -> &str {
        match update {
            whalerein_hub::LiveUpdate::Delta { text, .. }
            | whalerein_hub::LiveUpdate::Reset { text, .. } => text,
            _ => "",
        }
    }

    #[test]
    fn watch_scoping_ignores_foreign_notifications() {
        let mut watch = test_watch(Interests {
            conversation: true,
            questions: false,
            approvals: false,
        });
        for (method, params) in [
            (
                "history.batch",
                json!({"watch_id": "other", "session_id": "session", "cursor": "seq:1", "messages": []}),
            ),
            (
                "live.delta",
                json!({"watch_id": "watch", "session_id": "other", "attempt": "a",
                    "block_id": "text-0", "kind": "text", "text": "x"}),
            ),
            (
                "run_phase",
                json!({"watch_id": "other", "session_id": "session", "running": true}),
            ),
            (
                "session.gap",
                json!({"watch_id": "other", "session_id": "session", "reason": "overflow"}),
            ),
            // Interest gating: a conversation-only watch ignores questions.
            (
                "questions.changed",
                json!({"watch_id": "watch", "session_id": "session"}),
            ),
        ] {
            assert!(
                watch.project(notification(method, params)).is_empty(),
                "{method} must be ignored when it is not scoped to this watch"
            );
        }
    }

    #[test]
    fn malformed_watch_frames_fail_closed_as_scoped_gaps() {
        let mut watch = test_watch(Interests {
            conversation: true,
            questions: true,
            approvals: true,
        });
        for (method, params, reason) in [
            (
                "history.batch",
                json!({"watch_id": "watch", "session_id": "session", "messages": []}),
                "invalid-history-batch",
            ),
            (
                "history.batch",
                json!({"watch_id": "watch", "session_id": "session", "cursor": "seq:1",
                    "messages": [{"role": "assistant"}]}),
                "invalid-history-batch",
            ),
            (
                "history.reset",
                json!({"watch_id": "watch", "session_id": "session", "reason": 7}),
                "invalid-history-reset",
            ),
            (
                "live.started",
                json!({"watch_id": "watch", "session_id": "session", "attempt": ""}),
                "invalid-live-event",
            ),
            (
                "live.delta",
                json!({"watch_id": "watch", "session_id": "session", "attempt": "a",
                    "block_id": "text-0", "kind": "video", "text": "x"}),
                "invalid-live-event",
            ),
            (
                "live.ended",
                json!({"watch_id": "watch", "session_id": "session", "attempt": "a",
                    "committed": "yes"}),
                "invalid-live-event",
            ),
            (
                "run_phase",
                json!({"watch_id": "watch", "session_id": "session"}),
                "invalid-run-phase",
            ),
            (
                "session.upserted",
                json!({"watch_id": "watch", "session_id": "session", "session": {}}),
                "invalid-session-event",
            ),
            (
                "queue.changed",
                json!({"watch_id": "watch", "session_id": "session", "entries": {}}),
                "invalid-queue-event",
            ),
        ] {
            assert!(
                matches!(
                    watch.project(notification(method, params)).as_slice(),
                    [SourceEvent::Gap { reason: seen, .. }] if seen == reason
                ),
                "{method} must fail closed with {reason}"
            );
        }
    }

    #[test]
    fn optional_rfc_connection_notifications_decode() {
        let mut watch = test_watch(Interests {
            conversation: true,
            questions: false,
            approvals: false,
        });
        let events = watch.project(notification(
            "session.upserted",
            json!({
                "watch_id": "watch", "session_id": "session",
                "session": {
                    "session_id": "session", "title": "", "updated_at_unix_ms": 4,
                    "running": true, "queued_prompts": 2, "archived": false,
                    "needs_confirmation": true,
                },
            }),
        ));
        let [SourceEvent::SessionUpserted(summary)] = events.as_slice() else {
            panic!("expected one session upsert, got {events:?}");
        };
        assert_eq!(summary.native_id.0, "session");
        // An empty title falls back to the native id, like the inventory path.
        assert_eq!(summary.title, "session");
        assert_eq!(summary.queued_prompts, 2);
        assert_eq!(summary.scope.evidence, "session.upserted");

        assert!(matches!(
            watch
                .project(notification(
                    "session.withdrawn",
                    json!({"watch_id": "watch", "session_id": "session"}),
                ))
                .as_slice(),
            [SourceEvent::SessionWithdrawn { native_id }] if native_id.0 == "session"
        ));

        let events = watch.project(notification(
            "queue.changed",
            json!({
                "watch_id": "watch", "session_id": "session",
                "entries": [{
                    "id": "queue:one", "placement": "queued", "rpcId": "rpc-1",
                    "content": [{"type": "text", "text": "fixture"}],
                }],
            }),
        ));
        let [SourceEvent::QueueChanged { entries, .. }] = events.as_slice() else {
            panic!("expected one queue update, got {events:?}");
        };
        assert_eq!(entries[0].native_id, "queue:one");
        assert_eq!(entries[0].text, "fixture");
    }

    #[test]
    fn approval_changes_are_scoped_by_subscription_and_session() {
        let mut watch = test_watch(Interests {
            conversation: true,
            questions: false,
            approvals: true,
        });
        assert!(matches!(
            watch
                .project(notification(
                    "approval.changed",
                    json!({"subscription_id": "approvals", "kind": "asked", "approval": approval_json()}),
                ))
                .as_slice(),
            [SourceEvent::ApprovalRequested(request)] if request.native_id == "permission"
        ));
        assert!(matches!(
            watch
                .project(notification(
                    "approval.changed",
                    json!({"subscription_id": "approvals", "kind": "resolved", "approval": approval_json()}),
                ))
                .as_slice(),
            [SourceEvent::ApprovalResolved { native_id }] if native_id == "permission"
        ));
        // Another subscription, another session and an unrecognized kind are ignored.
        let mut other = approval_json();
        other["session_id"] = json!("other-session");
        for params in [
            json!({"subscription_id": "other", "kind": "asked", "approval": approval_json()}),
            json!({"subscription_id": "approvals", "kind": "asked", "approval": other}),
            json!({"subscription_id": "approvals", "kind": "future", "approval": approval_json()}),
        ] {
            assert!(watch
                .project(notification("approval.changed", params))
                .is_empty());
        }
        // A malformed approval payload fails closed instead of vanishing.
        assert!(matches!(
            watch
                .project(notification(
                    "approval.changed",
                    json!({"subscription_id": "approvals", "kind": "asked", "approval": {}}),
                ))
                .as_slice(),
            [SourceEvent::Gap { reason, .. }] if reason == "invalid-approval-event"
        ));
    }

    #[test]
    fn normalized_wait_state_maps_every_pending_input_kind() {
        let state = project_wait_state(WireWaitState {
            active: true,
            running: true,
            queue_available: true,
            pending_input: vec![
                "approval".into(),
                "question".into(),
                "approval".into(),
                "other".into(),
                "future".into(),
            ],
        });
        assert!(state.active && state.running && state.queue_available);
        assert_eq!(
            state.pending_input,
            [WaitInput::Approval, WaitInput::Question, WaitInput::Other]
        );
    }

    #[test]
    fn session_summaries_carry_inventory_evidence() {
        let summary = session_summary(
            WireSessionSummary {
                session_id: "session".into(),
                title: "Fixture".into(),
                cwd: Some("/fixture".into()),
                updated_at_unix_ms: 12,
                running: true,
                queued_prompts: 3,
                archived: true,
                needs_confirmation: true,
            },
            "registration",
            "session.list",
        );
        assert_eq!(summary.native_id.0, "session");
        assert_eq!(summary.title, "Fixture");
        assert_eq!(summary.updated_at_unix_ms, 12);
        assert_eq!(summary.scope.store_id.as_deref(), Some("registration"));
        assert_eq!(summary.scope.evidence, "session.list");
        assert!(summary.verified_target && summary.running && summary.archived);
        assert_eq!(summary.queued_prompts, 3);
        assert!(summary.needs_confirmation);
    }

    fn probe_test_connection(rpc: Arc<Transport>) -> AppServerConnection {
        use whalerein_hub::StoreKind;

        let spec = crate::tests::test_spec();
        let hello = Initialize {
            protocol_version: crate::protocol::PROTOCOL_VERSION,
            server_version: "test".into(),
            product: spec.product.into(),
            display_name: spec.display_name.into(),
            projection: spec.projection.into(),
            profile: "work".into(),
            profile_id: "profile".into(),
            profile_dir: "/tmp/profile".into(),
            home_dir: "/tmp/home".into(),
            incarnation_id: "incarnation-1".into(),
            capabilities: Vec::new(),
            features: crate::protocol::Features {
                live_text: false,
                live_reasoning: false,
                tool_activity: false,
                conversation_notices: false,
                attachments: false,
            },
            product_version: None,
        };
        let identity = InstanceIdentity {
            product_key: spec.product.into(),
            registration: "registration".into(),
            incarnation: "incarnation-1".into(),
            label: "Test".into(),
            store: StoreKind::Isolated,
        };
        AppServerConnection::new(
            spec,
            identity,
            CapabilitySet::new(),
            Instance {
                endpoint: String::new(),
                hello,
                rpc: Arc::clone(&rpc),
            },
        )
    }

    /// Registry reconciliation calls `probe_live`; at the request-table cap the
    /// probe is inconclusive and must not close a healthy saturated
    /// connection or fail its in-flight work. A closed peer still reports
    /// dead.
    #[tokio::test]
    async fn probe_live_keeps_saturated_connection_open_and_reports_closed_peer() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, BufReader};

        let (client, peer) = tokio::io::duplex(64 * 1024);
        let rpc = Arc::new(Transport::start(client));
        let connection = probe_test_connection(Arc::clone(&rpc));
        let seen = Arc::new(AtomicUsize::new(0));
        let peer_seen = Arc::clone(&seen);
        let peer_task = tokio::spawn(async move {
            let (reader, _writer) = tokio::io::split(peer);
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(_line)) = lines.next_line().await {
                peer_seen.fetch_add(1, Ordering::SeqCst);
            }
        });
        let mut holds = Vec::new();
        for index in 0..crate::transport::MAX_REQUESTS {
            let rpc = Arc::clone(&rpc);
            holds.push(tokio::spawn(async move {
                rpc.request_with_timeout("hold", json!({"index": index}), Duration::from_secs(30))
                    .await
            }));
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while seen.load(Ordering::SeqCst) < crate::transport::MAX_REQUESTS {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer must read every held request");

        assert!(
            connection.probe_live().await,
            "a saturated but healthy connection must stay live for registry reconciliation"
        );
        assert!(
            !connection.is_closed(),
            "probe_live must not close a saturated healthy connection"
        );
        assert!(
            holds.iter().all(|hold| !hold.is_finished()),
            "in-flight requests must not be failed by a saturated probe_live"
        );

        // The peer goes away: pending work fails closed and probe_live reports dead.
        peer_task.abort();
        let _ = peer_task.await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !connection.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer disconnect must close the transport");
        for hold in holds {
            let _ = hold.await;
        }
        assert!(!connection.probe_live().await);
        assert!(connection.is_closed());
    }

    /// A health probe queued behind one in-flight request can miss its own
    /// short bound on a slow peer. `probe_live` must classify that as
    /// inconclusive and return before Hub's 2 s live-probe deadline, keeping
    /// the connection and its pending request alive.
    #[tokio::test(start_paused = true)]
    async fn probe_live_treats_queued_timeout_as_inconclusive_before_registry_deadline() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, BufReader};

        let (client, peer) = tokio::io::duplex(64 * 1024);
        let rpc = Arc::new(Transport::start(client));
        let connection = Arc::new(probe_test_connection(Arc::clone(&rpc)));
        let seen = Arc::new(AtomicUsize::new(0));
        let peer_seen = Arc::clone(&seen);
        let peer_task = tokio::spawn(async move {
            let (reader, _writer) = tokio::io::split(peer);
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(_line)) = lines.next_line().await {
                peer_seen.fetch_add(1, Ordering::SeqCst);
            }
        });
        let hold = tokio::spawn({
            let rpc = Arc::clone(&rpc);
            async move {
                rpc.request_with_timeout("hold", json!({}), Duration::from_secs(30))
                    .await
            }
        });
        while seen.load(Ordering::SeqCst) < 1 {
            tokio::task::yield_now().await;
        }
        let probe = tokio::spawn({
            let connection = Arc::clone(&connection);
            async move { connection.probe_live().await }
        });
        while seen.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
        // The peer is slow to answer the queued probe: let the health probe's
        // own bound elapse, still well inside Hub's 2 s live-probe deadline.
        tokio::time::advance(crate::transport::HEALTH_PROBE_TIMEOUT + Duration::from_millis(1))
            .await;
        for _ in 0..20_000 {
            if probe.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            probe.is_finished(),
            "probe_live must resolve within its bound"
        );
        assert!(
            probe.await.unwrap(),
            "a queued probe timing out behind in-flight work must report live, not dead"
        );
        assert!(!connection.is_closed());
        assert!(!hold.is_finished(), "the pending request must stay alive");

        peer_task.abort();
        let _ = peer_task.await;
        let _ = hold.await;
        assert!(!connection.probe_live().await);
        assert!(connection.is_closed());
    }
}
