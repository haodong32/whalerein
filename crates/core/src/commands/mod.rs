//! Command submission, result polling and the command projection.
//!
//! Only this module writes the command journal. Intent is durable before I/O;
//! only proven-unsent failures remove it. Network retries reuse the same
//! request identity and encrypted payload. Cancellation keeps recovery metadata.

use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use prost::Message;
use whalerein_proto::{
    CommandAccepted, CommandResult, ErrorCode, GetCommandResult, HostRequest, PayloadPurpose,
    PayloadReference, RelayObjectReserveRequest, RequestKind, RequestPayload, RequestReceipt,
    RequestState, RequestStateNotice, RequestTransportMetadata, ResponsePayload,
};

use crate::access::{
    http::{receipt_matches_request, FINAL_LOOKUP_RESERVE},
    transport::TransportBudget,
    AccessClient, AccessError, RequestLaneClient,
};
use crate::api::{
    error_code_name, CommandHandle, CoreError, CoreResult, LifecycleReceipt,
    OnlineStatus as DomainStatus, QuestionReceiptInfo,
};
use crate::cache::{Cache, CommandIntent};
use crate::connection::{HostConnection, HostConnections, NoticeEvent, NoticeGuard, QueryPolicy};
use crate::pairing::PROTOCOL_VERSION;
use crate::security::{decode_frame, encode_frame, RequestAad, SecureChannel};
use crate::util::{now_unix_ms, random_id, sha256};

mod response;

use response::{
    check_result_bound, command_status, decrypt_response, decrypt_response_raw, delivery_id_of,
    error_code_of, lifecycle_receipt_matches, lifecycle_receipt_of, message_id_of,
    model_selection_of, question_receipt_of, response_error, source_response_error,
    state_is_proven, status_error,
};

pub const REQUEST_TTL_MS: i64 = 30_000;
/// Ordinary queries wait this long after publication for a reply before the
/// connection generation is retired. The 30s request TTL leaves room for a
/// retry on the replacement generation.
pub const QUERY_ATTEMPT_BUDGET: Duration = Duration::from_secs(12);
pub const MAX_SUBMIT_ATTEMPTS: u32 = 3;
/// How long a resumed foreground command waits for a terminal result notice
/// before spending its reserved authoritative lookup.
pub const FOREGROUND_WAIT: Duration = Duration::from_secs(10);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);
/// Longest a lease-renewal or read loop pauses on one quota hint. The next
/// attempt re-reads the server hint, so a long reset is followed in steps.
const QUOTA_BACKOFF_CEILING: Duration = Duration::from_secs(300);

struct SubmitFailure {
    error: CoreError,
    definitely_unsent: bool,
}

/// Submission receipt classification. Only the WebSocket command lane can
/// report a duplicate command id backed by an earlier durable request; the
/// receipt echoes that durable command id while answering this new request
/// identity.
#[derive(Debug)]
enum SubmittedReceipt {
    Receipt(RequestReceipt),
    DuplicateRejected(RequestReceipt),
}

impl SubmittedReceipt {
    fn receipt(&self) -> &RequestReceipt {
        match self {
            Self::Receipt(receipt) | Self::DuplicateRejected(receipt) => receipt,
        }
    }
}

/// Result of an authoritative recovery probe by durable command id.
#[derive(Debug)]
pub(crate) enum RecoveredCommand {
    /// The Host journal proved a terminal or explicitly-unknown outcome.
    Outcome(Box<CommandHandle>),
    /// The Host journal explicitly proved no command with this identity
    /// exists.
    NotFound,
    /// A durable row exists (or was expected) but did not reach a proven
    /// outcome within the foreground budget, or the budget expired after only
    /// retryable query failures. Never proof of absence; callers must not
    /// resubmit or report the identity as absent.
    Pending,
}

/// One journal recovery probe. Bundled so the probe entry points stay within
/// the argument-count lint while keeping identity and transport inputs explicit.
#[derive(Clone, Copy)]
pub(crate) struct RecoveryProbe<'a> {
    pub(crate) host_id: &'a str,
    pub(crate) device_id: &'a str,
    pub(crate) channel: &'a SecureChannel,
    pub(crate) request_id: &'a str,
    pub(crate) command_id: &'a str,
    pub(crate) wait_for_absent: bool,
}

struct Admission {
    config: crate::api::config::ConfigStore,
    profile: std::path::PathBuf,
    secrets: std::sync::Arc<dyn crate::security::SecretStore>,
}

/// Bounded, non-blocking renewal of one command's original request identity.
///
/// The task renewal is independent of result polling, so a slow heartbeat can
/// never stall terminal-result or deadline progress. Dropping the guard stops
/// renewal; there is no detached heartbeat after completion or cancellation.
/// A terminal response (404, revoked, rejected) stops renewal; a retryable
/// transport or RPC-wait timeout keeps renewing within the request lifetime.
struct CommandHeartbeat {
    task: JoinHandle<()>,
}

impl CommandHeartbeat {
    fn start(
        _access: Arc<AccessClient>,
        lane: Option<RequestLaneClient>,
        request_id: String,
    ) -> Self {
        let task = tokio::spawn(async move {
            loop {
                let result = match &lane {
                    Some(lane) => lane.heartbeat(&request_id).await,
                    #[cfg(test)]
                    None => _access.heartbeat_request(&request_id).await,
                    #[cfg(not(test))]
                    None => return,
                };
                match after_heartbeat(&result) {
                    Renewal::Continue(pause) => tokio::time::sleep(pause).await,
                    Renewal::Stop => break,
                }
            }
        });
        Self { task }
    }
}

/// What a lease-renewal loop does after one heartbeat attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Renewal {
    /// Renew again after this pause.
    Continue(Duration),
    /// The lease can no longer be renewed.
    Stop,
}

/// Decide the next step of a lease-renewal loop.
///
/// A quota block is not an authority failure and not an outage: the renewal
/// keeps going, backing off by the server's retry hint, so the command lease
/// resumes the moment the quota resets. Anything else that is not a transient
/// transport error ends the loop.
fn after_heartbeat(result: &Result<(), AccessError>) -> Renewal {
    match result {
        Ok(()) => Renewal::Continue(HEARTBEAT_INTERVAL),
        Err(error) if error.is_retryable_transport() => Renewal::Continue(HEARTBEAT_INTERVAL),
        Err(error) if error.quota_exhausted() => Renewal::Continue(quota_pause(error)),
        Err(_) => Renewal::Stop,
    }
}

/// How long to back off after a quota-blocked lane reply: the server hint,
/// never shorter than the normal heartbeat interval and never longer than the
/// ceiling. A missing hint falls back to the normal interval.
fn quota_pause(error: &AccessError) -> Duration {
    error
        .retry_after_ms
        .map(|ms| Duration::from_millis(u64::from(ms)))
        .unwrap_or(HEARTBEAT_INTERVAL)
        .clamp(HEARTBEAT_INTERVAL, QUOTA_BACKOFF_CEILING)
}

/// Whether a failed authoritative read may be tried again later. A quota block
/// on a read is transient: the request stays admitted and the next notice or
/// the final lookup reconciles it.
fn read_is_transient(error: &AccessError) -> bool {
    error.is_retryable_transport() || error.quota_exhausted()
}

impl Drop for CommandHeartbeat {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Attached before submission. Signals are scoped to this command identity
/// and arrive through the shared Host connection owner; dropping the guard
/// removes only this waiter.
struct ForegroundNotices {
    signals: mpsc::Receiver<NoticeEvent>,
    _guard: NoticeGuard,
    /// The shared connection was already subscribed when this waiter attached.
    receiver_ready: bool,
    last_seen: Option<(String, i64, i32)>,
}

impl ForegroundNotices {
    /// Return true when this notice is new and matches the invocation scope.
    /// Foreign, stale and duplicate notices are ignored and never fetched.
    fn accept(&mut self, notice: &RequestStateNotice, request: &HostRequest) -> bool {
        if notice.request_id != request.request_id
            || notice.host_id != request.host_id
            || notice.device_id != request.device_id
            || notice.command_id != request.command_id
        {
            return false;
        }
        let seen = self
            .last_seen
            .as_ref()
            .is_some_and(|(id, updated, status)| {
                id == &notice.request_id
                    && (*updated > notice.updated_at_unix_ms
                        || (*updated == notice.updated_at_unix_ms && *status == notice.status))
            });
        if seen {
            return false;
        }
        self.last_seen = Some((
            notice.request_id.clone(),
            notice.updated_at_unix_ms,
            notice.status,
        ));
        true
    }
}

pub struct CommandService {
    access: Arc<AccessClient>,
    cache: Arc<Cache>,
    host_fingerprint: Option<String>,
    admission: Option<Admission>,
    transport: TransportBudget,
    outbound_envelope_bytes: u64,
    /// Largest complete inline request this device sends. A larger sealed body
    /// is uploaded and submitted as a reference before any submit attempt.
    outbound_inline_bytes: u64,
    /// The shared per-Host connection owner. The query lane and command result
    /// notices both travel through it; a Core instance never opens a second
    /// foreground connection.
    connections: Option<Arc<HostConnections>>,
    connection: Option<Arc<HostConnection>>,
    /// Test-only legacy HTTP query lane. The production query path is WebSocket;
    /// this keeps the low-level commands fixtures that exercise the shared
    /// representation/decryption code without a WebSocket server meaningful. It is never
    /// reachable from a `Core` (which injects its connection registry).
    #[cfg(test)]
    legacy_http_query: bool,
}

impl CommandService {
    pub fn new(access: Arc<AccessClient>, cache: Arc<Cache>) -> Self {
        let transport = TransportBudget::default();
        Self {
            access,
            cache,
            host_fingerprint: None,
            admission: None,
            transport,
            outbound_envelope_bytes: transport.envelope_bytes,
            outbound_inline_bytes: transport.inline_request_bytes(),
            connections: None,
            connection: None,
            #[cfg(test)]
            legacy_http_query: true,
        }
    }

    /// Inject the shared Host connection registry owned by the Core instance.
    /// Queries and command notices never open an auxiliary connection.
    pub(crate) fn with_connections(mut self, connections: Arc<HostConnections>) -> Self {
        self.connections = Some(connections);
        #[cfg(test)]
        {
            self.legacy_http_query = false;
        }
        self
    }

    /// Inject one exact shared connection for a caller that already resolved
    /// and prepared it.
    #[cfg(test)]
    pub(crate) fn with_host_connection(mut self, connection: Arc<HostConnection>) -> Self {
        self.connection = Some(connection);
        #[cfg(test)]
        {
            self.legacy_http_query = false;
        }
        self
    }

    fn connection_for(&self, host_id: &str) -> CoreResult<Arc<HostConnection>> {
        if let Some(connection) = &self.connection {
            if connection.host_id() == host_id {
                return Ok(connection.clone());
            }
        }
        if let Some(connections) = &self.connections {
            if let Some(connection) = connections.running(host_id) {
                return Ok(connection);
            }
        }
        Err(CoreError::Unavailable(
            "host connection is not ready for the query lane".into(),
        ))
    }

    pub(crate) fn with_transport_budget(mut self, transport: TransportBudget) -> Self {
        self.transport = transport;
        // Locally valid overrides take effect; the peer minimum is applied by
        // `with_outbound_envelope` once the channel advertisement is known.
        self.outbound_envelope_bytes = transport.envelope_bytes;
        self.outbound_inline_bytes = transport.inline_request_bytes();
        self
    }

    pub(crate) fn with_outbound_envelope(mut self, envelope_bytes: u64) -> Self {
        self.outbound_envelope_bytes = envelope_bytes.min(self.transport.envelope_bytes);
        self
    }

    pub(crate) fn with_admission(
        mut self,
        config: crate::api::config::ConfigStore,
        profile: std::path::PathBuf,
        secrets: std::sync::Arc<dyn crate::security::SecretStore>,
    ) -> Self {
        self.admission = Some(Admission {
            config,
            profile,
            secrets,
        });
        self
    }

    pub(crate) fn with_host_fingerprint(mut self, fingerprint: Option<String>) -> Self {
        self.host_fingerprint = fingerprint;
        self
    }

    /// Submit an encrypted read-only query and wait for its terminal result.
    pub async fn query(
        &self,
        host_id: &str,
        device_id: &str,
        channel: &SecureChannel,
        payload: RequestPayload,
    ) -> CoreResult<ResponsePayload> {
        self.query_inner(host_id, device_id, channel, payload, None)
            .await
    }

    pub(crate) async fn query_wait(
        &self,
        host_id: &str,
        device_id: &str,
        channel: &SecureChannel,
        payload: RequestPayload,
        deadline: Instant,
    ) -> CoreResult<ResponsePayload> {
        self.query_inner(host_id, device_id, channel, payload, Some(deadline))
            .await
    }

    async fn query_inner(
        &self,
        host_id: &str,
        device_id: &str,
        channel: &SecureChannel,
        mut payload: RequestPayload,
        wait_deadline: Option<Instant>,
    ) -> CoreResult<ResponsePayload> {
        let source_sensitive = matches!(
            payload.payload.as_ref(),
            Some(whalerein_proto::request_payload::Payload::WaitSession(_))
                | Some(whalerein_proto::request_payload::Payload::ReadWaitState(_))
        );
        let safe_to_retry = safe_query_to_retry(&payload);
        let request_id = random_id(16);
        let ttl_ms = if let Some(deadline) = wait_deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(CoreError::Timeout);
            }
            let remaining_ms = remaining.as_nanos().div_ceil(1_000_000) as u32;
            let Some(whalerein_proto::request_payload::Payload::WaitSession(wait)) =
                payload.payload.as_mut()
            else {
                return Err(CoreError::InvalidInput("wait payload missing".into()));
            };
            let allowance = (remaining_ms / 5).min(500);
            wait.timeout_ms = remaining_ms - allowance;
            i64::from(remaining_ms)
        } else {
            REQUEST_TTL_MS
        };
        let expires_at = now_unix_ms() + ttl_ms;
        let aad = RequestAad {
            request_id: &request_id,
            host_id,
            device_id,
            kind: RequestKind::Query,
            command_id: "",
            expires_at_unix_ms: expires_at,
        };
        let frame = channel.seal_request(&aad, &payload.encode_to_vec())?;
        let mut request = build_request(
            &request_id,
            host_id,
            device_id,
            RequestKind::Query,
            "",
            Vec::new(),
            expires_at,
            channel.channel_id(),
            encode_frame(&frame),
        );
        request.trace_id = self.access.trace_id().to_owned();
        // This field is the encoded HTTPS result bound, not the raw logical
        // envelope; Access converts it back to a raw ciphertext allowance.
        request.transport = Some(RequestTransportMetadata {
            result_max_bytes: crate::access::http::https_body_limit(self.transport.envelope_bytes)
                as u64,
            grant_generation: 0,
            revocation_generation: 0,
            enrollment_generation: 0,
        });
        self.ensure_forwardable(&request)?;
        let policy = query_policy(wait_deadline);
        let state = self.run_query(&request, safe_to_retry, policy).await?;
        check_result_bound(&state, self.transport.envelope_bytes)?;
        let status = command_status(state.status)?;
        let result = decrypt_response_raw(channel, &aad, &state).map_err(|error| {
            if source_sensitive
                && !state.result_body.is_empty()
                && matches!(error, CoreError::ChannelMismatch)
            {
                CoreError::Security("wait response channel could not be verified".into())
            } else {
                error
            }
        });
        match status {
            DomainStatus::Succeeded => result.and_then(|payload| {
                if payload.error_code == 0 {
                    Ok(payload)
                } else if source_sensitive {
                    Err(source_response_error(&payload))
                } else {
                    Err(response_error(&payload))
                }
            }),
            DomainStatus::Failed | DomainStatus::Rejected | DomainStatus::HostOffline => {
                // A failed result may still carry an encrypted domain error.
                match result {
                    Ok(payload) if source_sensitive && payload.error_code != 0 => {
                        Err(source_response_error(&payload))
                    }
                    Ok(payload) => Err(response_error(&payload)),
                    // Any non-empty encrypted error body claims authentication;
                    // never mask corruption with its cleartext status copy.
                    Err(error) if !state.result_body.is_empty() => Err(error),
                    Err(_) => Err(status_error(status, error_code_of(&state)?)),
                }
            }
            DomainStatus::Unknown => Err(CoreError::UnknownResult),
            other => Err(CoreError::Internal(format!(
                "query ended in {}",
                other.as_str()
            ))),
        }
    }

    /// Publish one query on the shared WebSocket lane and wait on its correlated
    /// waiter. A connection replacement or WebSocket loss is retryable only for a
    /// safe read, and retries keep the original application deadline.
    async fn query_lane(
        &self,
        connection: &Arc<HostConnection>,
        request: &HostRequest,
        safe_to_retry: bool,
        policy: QueryPolicy,
    ) -> CoreResult<whalerein_proto::HostResult> {
        let cancellation = crate::api::Cancellation::new();
        let mut attempts = 0u32;
        loop {
            match connection.query(request, &cancellation, policy).await {
                Ok(result) => return Ok(result),
                Err(error)
                    if safe_to_retry
                        && error.is_retryable_transport()
                        && now_unix_ms() < request.expires_at_unix_ms
                        && attempts < 8 =>
                {
                    attempts = attempts.saturating_add(1);
                    // The next exchange waits for readiness under its original expiry.
                    let remaining = request
                        .expires_at_unix_ms
                        .saturating_sub(now_unix_ms())
                        .max(0) as u64;
                    tokio::time::sleep(Duration::from_millis(
                        remaining.min(100 * u64::from(attempts)),
                    ))
                    .await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Convert one WebSocket reply into the same stored-status shape the rest of the
    /// query path decrypts, resolving a result reference through its existing
    /// HTTPS object binding and bound.
    async fn resolve_query_reply(
        &self,
        result: whalerein_proto::HostResult,
        max_ciphertext_bytes: u64,
    ) -> CoreResult<RequestState> {
        let body = crate::access::transport::resolve_query_reply_body(
            &self.access,
            &result,
            max_ciphertext_bytes,
        )
        .await
        .map_err(CoreError::from)?;
        Ok(RequestState {
            request_id: result.request_id,
            host_id: result.host_id,
            device_id: result.device_id,
            status: result.status,
            command_id: result.command_id,
            payload_digest: result.payload_digest,
            result_body: body.unwrap_or_default(),
            error_code: result.error_code,
            error_message: result.error_message,
            channel_id: result.channel_id,
            ..Default::default()
        })
    }

    async fn run_query(
        &self,
        request: &HostRequest,
        safe_to_retry: bool,
        policy: QueryPolicy,
    ) -> CoreResult<RequestState> {
        let bound = self.admitted_result_bound(request);
        #[cfg(test)]
        if self.legacy_http_query && self.connection_for(&request.host_id).is_err() {
            let submitted = self
                .submit(request)
                .await
                .map_err(|failure| failure.error)?;
            if let Some(status) = DomainStatus::from_proto(submitted.receipt().status) {
                if status.is_terminal() && status != DomainStatus::Succeeded {
                    return Err(status_error(status, None));
                }
            }
            let state = self.access.wait_for_request(request, false).await?;
            return self.resolve_state(state, bound).await;
        }
        let connection = self.connection_for(&request.host_id)?;
        let result = self
            .query_lane(&connection, request, safe_to_retry, policy)
            .await?;
        self.resolve_query_reply(result, bound).await
    }

    /// Submit an encrypted control command. Returns as soon as the host has
    /// accepted it, or at its terminal state.
    pub async fn control(
        &self,
        host_id: &str,
        device_id: &str,
        channel: &SecureChannel,
        payload: RequestPayload,
    ) -> CoreResult<CommandHandle> {
        self.control_with_id(host_id, device_id, channel, payload, None)
            .await
    }

    pub async fn control_with_id(
        &self,
        host_id: &str,
        device_id: &str,
        channel: &SecureChannel,
        payload: RequestPayload,
        supplied_id: Option<&str>,
    ) -> CoreResult<CommandHandle> {
        self.control_with_identity(host_id, device_id, channel, payload, supplied_id, None)
            .await
    }

    pub async fn control_with_identity(
        &self,
        host_id: &str,
        device_id: &str,
        channel: &SecureChannel,
        payload: RequestPayload,
        supplied_id: Option<&str>,
        supplied_request_id: Option<&str>,
    ) -> CoreResult<CommandHandle> {
        let (command_kind, command_parent_session_id) = match &payload.payload {
            Some(whalerein_proto::request_payload::Payload::CreateSession(_)) => ("create", ""),
            Some(whalerein_proto::request_payload::Payload::ForkSession(request)) => {
                ("fork", request.session_id.as_str())
            }
            // A question answer is scoped to the session whose batch it
            // answers. Record that session beside the durable command identity
            // so recovery can refuse to attribute an answer handle to another
            // session without guessing from a caller-supplied batch id.
            Some(whalerein_proto::request_payload::Payload::AnswerQuestion(answer)) => {
                ("", answer.session_id.as_str())
            }
            _ => ("", ""),
        };
        let command_id = match supplied_id {
            Some("") => {
                return Err(CoreError::InvalidInput(
                    "command identity is required".into(),
                ));
            }
            Some(value) => value.to_owned(),
            None => random_id(16),
        };
        let request_id = supplied_request_id.map_or_else(|| random_id(16), str::to_owned);
        let expires_at = now_unix_ms() + REQUEST_TTL_MS;
        let aad = RequestAad {
            request_id: &request_id,
            host_id,
            device_id,
            kind: RequestKind::Command,
            command_id: &command_id,
            expires_at_unix_ms: expires_at,
        };
        let frame = channel.seal_request(&aad, &payload.encode_to_vec())?;
        let body = encode_frame(&frame);
        let digest = sha256(&body).to_vec();
        let mut request = build_request(
            &request_id,
            host_id,
            device_id,
            RequestKind::Command,
            &command_id,
            digest,
            expires_at,
            channel.channel_id(),
            body,
        );
        request.trace_id = self.access.trace_id().to_owned();
        // This field is the encoded HTTPS result bound, not the raw logical
        // envelope; Access converts it back to a raw ciphertext allowance.
        request.transport = Some(RequestTransportMetadata {
            result_max_bytes: crate::access::http::https_body_limit(self.transport.envelope_bytes)
                as u64,
            grant_generation: 0,
            revocation_generation: 0,
            enrollment_generation: 0,
        });
        self.ensure_forwardable(&request)?;
        let admission_guard = if let Some(admission) = &self.admission {
            #[cfg(feature = "protocol-testing")]
            if let Some(path) = std::env::var_os("WHALEREIN_TEST_ADMISSION_READY") {
                std::fs::write(path, b"waiting")
                    .map_err(|_| CoreError::Internal("test barrier failed".into()))?;
            }
            let guard = crate::security::device::ProfileLock::acquire_admission_async(
                &admission.profile,
                std::time::Instant::now()
                    + std::time::Duration::from_millis(
                        expires_at.saturating_sub(now_unix_ms()).max(0) as u64,
                    ),
            )
            .await
            .map_err(|_| CoreError::Unavailable("profile admission lock unavailable".into()))?;
            if now_unix_ms() >= expires_at {
                return Err(CoreError::Unavailable(
                    "request expired before admission".into(),
                ));
            }
            let config = admission.config.load()?.ok_or(CoreError::NotPaired)?;
            let current = match self.access.cloud_session_current(Some(device_id))? {
                Some(true) => true,
                Some(false) => return Err(CoreError::AuthenticationRequired),
                None => {
                    let token = crate::security::load_device_token(&admission.secrets, device_id)?
                        .ok_or(CoreError::NotPaired)?;
                    self.access.has_token(&token)
                }
            };
            let key = admission
                .secrets
                .load(&crate::security::keys::cache_key(device_id))?
                .ok_or(CoreError::NotPaired)?;
            if let Some(state) = crate::api::core::revoked_commands::marker_in(guard.directory())? {
                return Err(if state.starts_with("confirmed") {
                    #[cfg(windows)]
                    self.cache.release_for_revocation()?;
                    CoreError::Revoked
                } else {
                    CoreError::Unavailable("authorization verification is pending; inspect the pairing or retry revocation".into())
                });
            }
            if config.device_id != device_id
                || url::Url::parse(&config.access_url).ok().as_ref() != Some(self.access.base_url())
                || !current
                || !self.cache.has_key(&key)
            {
                return Err(CoreError::Revoked);
            }
            Some(guard)
        } else {
            None
        };
        self.cache.record_typed_command_intent(CommandIntent {
            request_id: &request_id,
            command_id: &command_id,
            host_id,
            device_id,
            access_url: self.access.base_url().as_str(),
            host_fingerprint: self.host_fingerprint.as_deref().unwrap_or(""),
            command_kind,
            command_parent_session_id,
        })?;
        drop(admission_guard);
        // Attach the scoped WebSocket receiver before the request can be submitted,
        // so a result published before the wait is installed is still routed
        // to this invocation.
        let mut notices = self.attach_notices(&request);
        // A sealed body above the effective encoded request budget is uploaded
        // and finished first. Only then is the reference submitted. The
        // original request id, command id and payload digest are unchanged, so
        // an upload retry can never create a second execution.
        if let Err(error) = self.ensure_representation(&mut request).await {
            drop(notices.take());
            self.cache.remove_unsent_command(&request_id)?;
            return Err(error);
        }
        let submitted = match self.submit(&request).await {
            Ok(submitted) => submitted,
            Err(failure) => {
                if failure.definitely_unsent {
                    self.cache.remove_unsent_command(&request_id)?;
                }
                return Err(failure.error);
            }
        };
        let receipt = match submitted {
            SubmittedReceipt::Receipt(receipt) => receipt,
            SubmittedReceipt::DuplicateRejected(_) => {
                // Access rejects a duplicate command id submitted under a new
                // request id with a receipt naming the durable command. Its
                // identity was already checked against this request in
                // `submit`; the new request has no durable row to wait on, so
                // recover the Host journal outcome by command id instead of
                // treating the rejection as a failed or unauthorized command
                // (WIRE).
                return self
                    .recover_duplicate_command(
                        host_id,
                        device_id,
                        channel,
                        &request_id,
                        &command_id,
                    )
                    .await;
            }
        };
        let receipt_status = command_status(receipt.status)?;
        // The original R is registered now; renew exactly it while the Host
        // acceptance receipt and the terminal result are awaited.
        let _heartbeat = CommandHeartbeat::start(
            self.access.clone(),
            self.request_lane_for(&request.host_id),
            request_id.clone(),
        );
        // A terminal copy can describe a previously attempted command. In
        // particular, an WebSocket completion ACK may be lost after delivery, so
        // host_offline is not by itself proof that the command was unsent.
        match receipt_status {
            DomainStatus::Unknown => {
                self.project(&request_id, &command_id, receipt_status, None)?;
                return Err(CoreError::UnknownResult);
            }
            DomainStatus::Received | DomainStatus::HostAccepted => {
                self.project(&request_id, &command_id, receipt_status, None)?;
            }
            DomainStatus::Succeeded
            | DomainStatus::Failed
            | DomainStatus::Rejected
            | DomainStatus::HostOffline => {}
        }

        let state = self
            .wait_foreground(
                notices.as_mut(),
                &request,
                true,
                Some(receipt.expires_at_unix_ms),
            )
            .await?;
        let bound = self.admitted_result_bound(&request);
        let state = self.resolve_state(state, bound).await?;
        let status = command_status(state.status)?;
        if matches!(
            status,
            DomainStatus::Received | DomainStatus::HostAccepted | DomainStatus::Unknown
        ) {
            self.project(&request_id, &command_id, status, error_code_of(&state)?)?;
        }

        let decrypted = check_result_bound(&state, self.transport.envelope_bytes)
            .and_then(|()| decrypt_response(channel, &aad, &state));
        match status {
            DomainStatus::HostAccepted | DomainStatus::Succeeded => {
                let (message_id, delivery_id, model_selection, lifecycle_receipt, question_receipt) =
                    match decrypted {
                        Ok(payload) => (
                            message_id_of(&payload),
                            delivery_id_of(&payload),
                            model_selection_of(&payload),
                            lifecycle_receipt_of(&payload)?,
                            question_receipt_of(&payload)?,
                        ),
                        Err(CoreError::ChannelMismatch) => {
                            return Err(CoreError::StaleCommand {
                                request_id: request_id.clone(),
                                command_id: command_id.clone(),
                            });
                        }
                        Err(CoreError::UnknownResult)
                            if status == DomainStatus::HostAccepted
                                && state.result_body.is_empty() =>
                        {
                            (None, None, None, None, None)
                        }
                        Err(error) => return Err(error),
                    };
                if status == DomainStatus::Succeeded
                    && !command_kind.is_empty()
                    && !lifecycle_receipt_matches(
                        lifecycle_receipt.as_ref(),
                        command_kind,
                        command_parent_session_id,
                    )
                {
                    return Err(CoreError::UnknownResult);
                }
                if status == DomainStatus::Succeeded {
                    self.project(&request_id, &command_id, status, error_code_of(&state)?)?;
                }
                Ok(CommandHandle {
                    request_id,
                    command_id,
                    status,
                    message_id,
                    delivery_id,
                    model_selection,
                    lifecycle_receipt,
                    question_receipt,
                })
            }
            DomainStatus::Failed | DomainStatus::Rejected | DomainStatus::HostOffline => {
                match decrypted {
                    // An authenticated success payload contradicts the outer
                    // negative status; recover from the Host journal.
                    Ok(_) | Err(CoreError::ChannelMismatch) => Err(CoreError::StaleCommand {
                        request_id: request_id.clone(),
                        command_id: command_id.clone(),
                    }),
                    Err(error @ CoreError::Host { .. }) => {
                        self.project(&request_id, &command_id, status, error_code_of(&state)?)?;
                        Err(error)
                    }
                    // A bodyless negative status is not source proof. Ask the
                    // Host journal about this same identity without replaying it.
                    Err(CoreError::UnknownResult) if state.result_body.is_empty() => {
                        Err(CoreError::StaleCommand {
                            request_id: request_id.clone(),
                            command_id: command_id.clone(),
                        })
                    }
                    Err(error) => Err(error),
                }
            }
            DomainStatus::Unknown => Err(CoreError::UnknownResult),
            other => Err(CoreError::Internal(format!(
                "command ended in {}",
                other.as_str()
            ))),
        }
    }

    /// Wait for the host to produce a terminal payload for an already accepted
    /// command. The wait is notification-driven: it attaches the scoped WebSocket
    /// receiver, reconciles the original command once, reads the authoritative
    /// result only on a matching notice or reconnect, and reserves exactly one
    /// final read before reporting an unconfirmed outcome. A fresh secure
    /// channel still recovers the original outcome through `GetCommandResult`.
    pub async fn await_command_result(
        &self,
        host_id: &str,
        device_id: &str,
        channel: &SecureChannel,
        request_id: &str,
        command_id: &str,
    ) -> CoreResult<CommandHandle> {
        // Terminal-result queries use their own request ids. Renewal must
        // remain bound to the original accepted command R.
        let _heartbeat = CommandHeartbeat::start(
            self.access.clone(),
            self.request_lane_for(host_id),
            request_id.to_owned(),
        );
        // Attach before resuming the wait so an already-published terminal
        // notice is not lost.
        let mut notices = self.attach_command_notices(host_id, device_id, request_id, command_id);
        let budget = FOREGROUND_WAIT + FINAL_LOOKUP_RESERVE;
        let final_reserve = FINAL_LOOKUP_RESERVE.min(budget);
        let deadline = Instant::now() + budget;

        // Reconcile once on attach/resume by the original command identity.
        let probe = self
            .get_command_result(host_id, device_id, channel, command_id)
            .await;
        if let Some(outcome) = self.command_probe_outcome(request_id, command_id, probe) {
            return outcome;
        }
        let mut recovery_attempt = 0u32;
        let mut receiver_ready = notices.as_ref().is_some_and(|watch| watch.receiver_ready);
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            if remaining <= final_reserve {
                break;
            }
            let slice = (remaining - final_reserve).min(Duration::from_secs(2));
            let mut read_now = false;
            if receiver_ready {
                match notices.as_mut() {
                    Some(watch) => match tokio::time::timeout(slice, watch.signals.recv()).await {
                        Ok(Some(NoticeEvent::Notice(notice))) => {
                            // The notice carries the original request/command
                            // identity; it is a hint, never the result itself.
                            let scope = HostRequest {
                                request_id: request_id.to_owned(),
                                host_id: host_id.to_owned(),
                                device_id: device_id.to_owned(),
                                command_id: command_id.to_owned(),
                                ..Default::default()
                            };
                            read_now = watch.accept(&notice, &scope);
                        }
                        Ok(Some(NoticeEvent::Reconnected)) => read_now = true,
                        Ok(None) => break,
                        // A connected receiver with no notice performs no
                        // status fetch: the final lookup covers a lost notice.
                        Err(_) => {}
                    },
                    None => break,
                }
            } else {
                // Until the first successful subscription the receiver cannot
                // deliver notices. Bounded recovery reads keep an already
                // accepted command recoverable without a fixed poll loop.
                match notices.as_mut() {
                    Some(watch) => match tokio::time::timeout(slice, watch.signals.recv()).await {
                        Ok(Some(NoticeEvent::Reconnected)) => {
                            receiver_ready = true;
                            read_now = true;
                        }
                        Ok(Some(NoticeEvent::Notice(notice))) => {
                            receiver_ready = true;
                            let scope = HostRequest {
                                request_id: request_id.to_owned(),
                                host_id: host_id.to_owned(),
                                device_id: device_id.to_owned(),
                                command_id: command_id.to_owned(),
                                ..Default::default()
                            };
                            read_now = watch.accept(&notice, &scope);
                        }
                        Ok(None) => break,
                        Err(_) => {
                            if recovery_attempt < 4 {
                                let backoff = Duration::from_millis(100 * (1 << recovery_attempt));
                                tokio::time::sleep(backoff.min(remaining - final_reserve)).await;
                                recovery_attempt = recovery_attempt.saturating_add(1);
                                read_now = true;
                            } else {
                                tokio::time::sleep(slice).await;
                            }
                        }
                    },
                    None => {
                        if recovery_attempt < 4 {
                            let backoff = Duration::from_millis(100 * (1 << recovery_attempt));
                            tokio::time::sleep(backoff.min(remaining - final_reserve)).await;
                            recovery_attempt = recovery_attempt.saturating_add(1);
                            read_now = true;
                        } else {
                            tokio::time::sleep(slice).await;
                        }
                    }
                }
            }
            if !read_now {
                continue;
            }
            let probe = self
                .get_command_result(host_id, device_id, channel, command_id)
                .await;
            match self.command_probe_outcome(request_id, command_id, probe) {
                Some(outcome) => return outcome,
                None => continue,
            }
        }

        // The one reserved final authoritative read.
        let probe = self
            .get_command_result(host_id, device_id, channel, command_id)
            .await;
        match self.command_probe_outcome(request_id, command_id, probe) {
            Some(outcome) => outcome,
            None => Err(CoreError::Timeout),
        }
    }

    /// Classify one authoritative `GetCommandResult` probe. `None` means the
    /// original command is still pending; `Some` is the final handle or error.
    fn command_probe_outcome(
        &self,
        request_id: &str,
        command_id: &str,
        probe: CoreResult<CommandResult>,
    ) -> Option<CoreResult<CommandHandle>> {
        match probe {
            Ok(result)
                if matches!(
                    DomainStatus::from_proto(result.status),
                    Some(DomainStatus::Received | DomainStatus::HostAccepted)
                ) =>
            {
                None
            }
            Ok(result) => Some(self.handle_from_command_result(request_id, command_id, &result)),
            Err(CoreError::UnknownResult) => None,
            // Revocation, authority closure and actionable re-auth outcomes
            // are proven terminal outcomes for this command identity. Preserve
            // them instead of reporting UnknownResult; only
            // authorization-lost outcomes trigger channel-recovery
            // resubmission.
            Err(error)
                if matches!(
                    error,
                    CoreError::ChannelMismatch
                        | CoreError::FingerprintMismatch { .. }
                        | CoreError::Security(_)
                        | CoreError::ProtocolIncompatible
                        | CoreError::Revoked
                        | CoreError::RevokedRetentionUnverified
                        | CoreError::AuthenticationRequired
                        | CoreError::AuthorizationExpired
                        | CoreError::AuthorityClosed(_)
                ) || error.device_authorization_lost() =>
            {
                Some(Err(error))
            }
            // A transient transport failure is not a rejection of the
            // already-admitted original control; bounded recovery keeps its
            // identity pending.
            Err(CoreError::Unavailable(_) | CoreError::Timeout) => None,
            // Any other authoritative query failure cannot produce a proven
            // outcome for this probe; report the original identity as unknown.
            // That includes a Host-scoped authority refusal during the result
            // probe, which is indistinguishable here from a rejected
            // GetCommandResult query, and a definitive Host rejection: the
            // accepted command may have executed either way. Session re-auth
            // outcomes above are terminal like Revoked and remain actionable.
            Err(_) => Some(Err(CoreError::UnknownResult)),
        }
    }

    /// Recover the durable outcome of a command id that Access rejected as a
    /// duplicate submitted under a new request id.
    ///
    /// The new request identity has no durable Access row to wait on, so the
    /// Host journal is authoritative. Probe it by command id within the
    /// foreground budget without replaying the command; a found row that is
    /// still `Admitted` or `Unknown` is not proof of failure, so the pending
    /// identity is kept until the budget expires.
    ///
    /// When this profile still holds the original pending identity for the
    /// same command, recover onto that identity and drop the rejected new one.
    /// Otherwise the projection would settle a request identity that never had
    /// a durable row while the original identity stayed pending, and
    /// `operation list` would report the same command twice.
    async fn recover_duplicate_command(
        &self,
        host_id: &str,
        device_id: &str,
        channel: &SecureChannel,
        request_id: &str,
        command_id: &str,
    ) -> CoreResult<CommandHandle> {
        let original_request_id = self
            .cache
            .pending_commands()?
            .into_iter()
            .find(|pending| {
                pending.command_id == command_id
                    && pending.host_id == host_id
                    && pending.device_id == device_id
                    && pending.request_id != request_id
            })
            .map(|pending| pending.request_id);
        let projection_request_id = match original_request_id {
            Some(original) => {
                // The rejected request identity registered no durable row;
                // discard it so it never shows up as its own command.
                self.cache.remove_unsent_command(request_id)?;
                original
            }
            None => request_id.to_owned(),
        };
        match self
            .recover_command_by_id(
                host_id,
                device_id,
                channel,
                &projection_request_id,
                command_id,
                true,
            )
            .await?
        {
            RecoveredCommand::Outcome(handle) => Ok(*handle),
            RecoveredCommand::NotFound | RecoveredCommand::Pending => Err(CoreError::UnknownResult),
        }
    }

    /// Probe the Host journal by command id within the foreground budget.
    ///
    /// `wait_for_absent` distinguishes a duplicate (whose original may still be
    /// reaching the journal) from a recovery-first probe that may legitimately
    /// name a command that was never submitted. No probe replays the command.
    /// `ChannelMismatch` becomes `StaleCommand` so the caller can retry on a
    /// fresh channel.
    ///
    /// `NotFound` is returned only when the Host explicitly answered that no
    /// row exists. Running out of budget is never proof of absence: even when
    /// every probe failed with retryable transport or query errors, the
    /// identity stays `Pending` so callers do not resubmit or report the
    /// command as absent.
    pub(crate) async fn recover_command_by_id(
        &self,
        host_id: &str,
        device_id: &str,
        channel: &SecureChannel,
        request_id: &str,
        command_id: &str,
        wait_for_absent: bool,
    ) -> CoreResult<RecoveredCommand> {
        let probe = RecoveryProbe {
            host_id,
            device_id,
            channel,
            request_id,
            command_id,
            wait_for_absent,
        };
        self.recover_command_by_id_within(FOREGROUND_WAIT, &probe)
            .await
    }

    /// Test-only entry point with a shortened foreground budget so tests can
    /// exercise budget exhaustion without waiting the production interval.
    #[cfg(test)]
    pub(crate) async fn recover_command_by_id_with_budget(
        &self,
        budget: Duration,
        probe: &RecoveryProbe<'_>,
    ) -> CoreResult<RecoveredCommand> {
        self.recover_command_by_id_within(budget, probe).await
    }

    async fn recover_command_by_id_within(
        &self,
        budget: Duration,
        probe: &RecoveryProbe<'_>,
    ) -> CoreResult<RecoveredCommand> {
        let RecoveryProbe {
            host_id,
            device_id,
            channel,
            request_id,
            command_id,
            wait_for_absent,
        } = *probe;
        let deadline = Instant::now() + budget;
        let mut attempt = 0u32;
        loop {
            match self
                .lookup_command_result(host_id, device_id, channel, command_id)
                .await
            {
                Ok(Some(result)) => {
                    let status = command_status(result.status)?;
                    if !matches!(status, DomainStatus::Received | DomainStatus::HostAccepted) {
                        match self.handle_from_command_result(request_id, command_id, &result) {
                            Ok(handle) => {
                                return Ok(RecoveredCommand::Outcome(Box::new(handle)));
                            }
                            // Found but not terminal yet (Admitted or Unknown):
                            // not proof of failure; keep probing.
                            Err(CoreError::UnknownResult) => {}
                            Err(error) => return Err(error),
                        }
                    }
                }
                Ok(None) if !wait_for_absent => return Ok(RecoveredCommand::NotFound),
                Ok(None) => {}
                Err(CoreError::ChannelMismatch) => {
                    return Err(CoreError::StaleCommand {
                        request_id: request_id.to_owned(),
                        command_id: command_id.to_owned(),
                    });
                }
                Err(error)
                    if error.device_authorization_lost()
                        || matches!(
                            error,
                            CoreError::Revoked
                                | CoreError::RevokedRetentionUnverified
                                | CoreError::AuthenticationRequired
                                | CoreError::AuthorizationExpired
                                | CoreError::AuthorityClosed(_)
                                | CoreError::FingerprintMismatch { .. }
                                | CoreError::Security(_)
                                | CoreError::ProtocolIncompatible
                        ) =>
                {
                    return Err(error);
                }
                Err(CoreError::UnknownResult | CoreError::Timeout | CoreError::Unavailable(_)) => {}
                // Any other query refusal is not proof about the durable
                // command; report the safe unknown instead of a failure.
                Err(_) => return Err(CoreError::UnknownResult),
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // The budget expired without an authoritative answer. A
                // recovery-first probe may have seen only retryable transport
                // or query failures, so absence is not proven here; callers
                // must keep the identity pending.
                return Ok(RecoveredCommand::Pending);
            }
            let backoff = Duration::from_millis(100u64 << attempt.min(4));
            tokio::time::sleep(backoff.min(remaining)).await;
            attempt = attempt.saturating_add(1);
        }
    }

    /// Read the Host journal entry for one command id. `Ok(None)` means the
    /// Host explicitly proved the command is absent; transport and query
    /// failures stay `Err`.
    async fn lookup_command_result(
        &self,
        host_id: &str,
        device_id: &str,
        channel: &SecureChannel,
        command_id: &str,
    ) -> CoreResult<Option<CommandResult>> {
        let response = self
            .query(
                host_id,
                device_id,
                channel,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::GetCommandResult(
                        GetCommandResult {
                            command_id: command_id.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::CommandResult(result)) => {
                if result.found {
                    Ok(Some(result))
                } else {
                    Ok(None)
                }
            }
            _ => Err(CoreError::ProtocolIncompatible),
        }
    }

    /// Recover a terminal command payload over the current channel after a
    /// reconnect. The host is the execution dedupe point, keyed by command id.
    pub async fn get_command_result(
        &self,
        host_id: &str,
        device_id: &str,
        channel: &SecureChannel,
        command_id: &str,
    ) -> CoreResult<CommandResult> {
        self.lookup_command_result(host_id, device_id, channel, command_id)
            .await?
            .ok_or(CoreError::UnknownResult)
    }

    /// Decode the terminal payload carried by a `CommandResult`.
    ///
    /// A non-empty result payload must carry exactly one known
    /// `ResponsePayload` variant; an unknown oneof is a protocol violation. A
    /// bodyless result is legitimate for control commands without a typed
    /// response (queue edit, interrupt, approval decision), and typed lifecycle
    /// receipts are validated by the caller that knows the expected kind.
    pub fn decode_command_result(result: &CommandResult) -> CoreResult<Option<ResponsePayload>> {
        if result.result_payload.is_empty() {
            // Bodyless results are legitimate: queue edits, interrupt and
            // approval decisions succeed without a response variant. Typed
            // lifecycle receipts are validated by the caller that knows the
            // expected command kind.
            return Ok(None);
        }
        let payload = ResponsePayload::decode(result.result_payload.as_slice())
            .map_err(|_| CoreError::Internal("invalid command result payload".into()))?;
        if payload.error_code != 0 {
            return Err(response_error(&payload));
        }
        // A known status with no known payload variant means a newer peer sent
        // a variant this build cannot render; reject it instead of reporting an
        // empty success.
        whalerein_proto::required_oneof(payload.payload.as_ref(), "ResponsePayload")
            .map_err(crate::api::wire_error)?;
        Ok(Some(payload))
    }

    /// Build a handle from a recovered `GetCommandResult` response and update
    /// the projection for the original request.
    pub fn handle_from_command_result(
        &self,
        request_id: &str,
        command_id: &str,
        result: &CommandResult,
    ) -> CoreResult<CommandHandle> {
        let status = command_status(result.status)?;
        let code = match ErrorCode::try_from(result.error_code) {
            Ok(ErrorCode::Unspecified) => None,
            Ok(code) => Some(code),
            // A non-zero error code this build does not know can only come
            // from a newer peer; surface the upgrade contract instead of
            // degrading to `internal`.
            Err(_) => return Err(CoreError::ProtocolIncompatible),
        };
        // A definitive failure settles even if its payload returns a domain error.
        // Successful outcomes stay recoverable until their result validates.
        if matches!(
            status,
            DomainStatus::Failed | DomainStatus::Rejected | DomainStatus::HostOffline
        ) {
            self.project_status(request_id, command_id, status, code)?;
        }
        let payload = Self::decode_command_result(result)?;
        let message_id = payload.as_ref().and_then(message_id_of);
        let delivery_id = payload.as_ref().and_then(delivery_id_of);
        let model_selection = payload.as_ref().and_then(model_selection_of);
        let lifecycle_receipt = payload
            .as_ref()
            .map(lifecycle_receipt_of)
            .transpose()?
            .flatten();
        let question_receipt = payload
            .as_ref()
            .map(question_receipt_of)
            .transpose()?
            .flatten();
        let (expected_kind, expected_parent) =
            self.cache.command_identity(request_id)?.unwrap_or_default();
        if status == DomainStatus::Succeeded
            && !expected_kind.is_empty()
            && !lifecycle_receipt_matches(
                lifecycle_receipt.as_ref(),
                &expected_kind,
                &expected_parent,
            )
        {
            return Err(CoreError::UnknownResult);
        }
        self.project_status(request_id, command_id, status, code)?;
        match status {
            DomainStatus::Succeeded | DomainStatus::HostAccepted => Ok(CommandHandle {
                request_id: request_id.to_owned(),
                command_id: command_id.to_owned(),
                status,
                message_id,
                delivery_id,
                model_selection,
                lifecycle_receipt,
                question_receipt,
            }),
            DomainStatus::Failed | DomainStatus::Rejected | DomainStatus::HostOffline => {
                Err(status_error(status, code))
            }
            DomainStatus::Unknown
                if lifecycle_receipt.as_ref().is_some_and(|receipt| {
                    matches!(receipt.disposition.as_str(), "FAILED" | "UNKNOWN")
                }) =>
            {
                Ok(CommandHandle {
                    request_id: request_id.to_owned(),
                    command_id: command_id.to_owned(),
                    status,
                    message_id,
                    delivery_id,
                    model_selection,
                    lifecycle_receipt,
                    question_receipt,
                })
            }
            DomainStatus::Unknown => Err(CoreError::UnknownResult),
            other => Err(CoreError::Internal(format!(
                "command ended in {}",
                other.as_str()
            ))),
        }
    }

    /// Update the command projection. Only `commands` writes this table.
    pub fn project_status(
        &self,
        request_id: &str,
        command_id: &str,
        status: DomainStatus,
        error_code: Option<ErrorCode>,
    ) -> CoreResult<()> {
        self.project(request_id, command_id, status, error_code)
    }

    fn project(
        &self,
        request_id: &str,
        command_id: &str,
        status: DomainStatus,
        error_code: Option<ErrorCode>,
    ) -> CoreResult<()> {
        let error_name = error_code.map(error_code_name);
        self.cache
            .put_command(request_id, command_id, status, error_name)?;
        Ok(())
    }

    /// Upload and finish the exact sealed body when the inline complete request
    /// would exceed the effective encoded request budget. The reference is
    /// submitted only after finish succeeds; small bodies stay inline.
    async fn ensure_representation(&self, request: &mut HostRequest) -> CoreResult<()> {
        if request.body.is_empty() || request.encoded_len() as u64 <= self.outbound_inline_bytes {
            return Ok(());
        }
        let body = std::mem::take(&mut request.body);
        let digest = sha256(&body).to_vec();
        if body.len() as u64 > self.outbound_envelope_bytes {
            return Err(CoreError::Api {
                code: Some(ErrorCode::PayloadTooLarge),
                message: "logical request exceeds transport budget".into(),
            });
        }
        let reference = self.upload_reference(request, &body, &digest).await?;
        request.payload_digest = digest;
        request.body_reference = Some(reference);
        // The reference request itself must fit before it is ever submitted.
        ensure_forwardable_with(request, self.outbound_envelope_bytes).map_err(|_| CoreError::Api {
            code: Some(ErrorCode::PayloadTooLarge),
            message: "reference request exceeds transport budget".into(),
        })
    }

    async fn upload_reference(
        &self,
        request: &HostRequest,
        body: &[u8],
        digest: &[u8],
    ) -> CoreResult<PayloadReference> {
        let reserve = RelayObjectReserveRequest {
            relay_version: crate::access::transport::RELAY_EPOCH_V6,
            host_id: request.host_id.clone(),
            device_id: request.device_id.clone(),
            session_id: self
                .access
                .cloud_session_id()
                .unwrap_or_default()
                .to_owned(),
            channel_id: request.channel_id.clone(),
            purpose: PayloadPurpose::Request as i32,
            part_id: String::new(),
            ciphertext_bytes: body.len() as u64,
            sha256: digest.to_vec(),
            expires_at_unix_ms: request.expires_at_unix_ms,
            signed_at_unix_ms: 0,
            signature: Vec::new(),
            // The device reserves the command body before durable admission.
            // Only Host result objects refer to an existing query waiter.
            ..Default::default()
        };
        // Reserve, upload and finish stay one operation inside the Access
        // client: backend selection, part numbers and ETags never reach this
        // business-facing layer.
        let object = self.access.publish_relay_object(&reserve, body).await?;
        Ok(PayloadReference {
            object_id: object.object_id,
            owner_node_id: object.owner_node_id,
            ciphertext_bytes: object.ciphertext_bytes,
            sha256: object.sha256,
            expires_at_unix_ms: object.expires_at_unix_ms,
            purpose: object.purpose,
        })
    }

    /// Resolve a stored status copy to its complete verified result body so the
    /// rest of the command path applies identical AEAD and business checks for
    /// the inline and referenced representations. `max_ciphertext_bytes` is
    /// the result bound the request admitted to Access.
    async fn resolve_state(
        &self,
        state: RequestState,
        max_ciphertext_bytes: u64,
    ) -> CoreResult<RequestState> {
        let body = crate::access::transport::resolve_request_state_body(
            &self.access,
            &state,
            max_ciphertext_bytes,
        )
        .await
        .map_err(CoreError::from)?;
        let mut resolved = state;
        resolved.result_body = body.unwrap_or_default();
        resolved.result_reference = None;
        Ok(resolved)
    }

    /// The logical ciphertext bound for a referenced result. `transport.result_max_bytes`
    /// carries the expanded HTTPS JSON body limit, so clamp to `self.transport.envelope_bytes`.
    fn admitted_result_bound(&self, request: &HostRequest) -> u64 {
        request
            .transport
            .as_ref()
            .filter(|transport| transport.result_max_bytes > 0)
            .map_or(self.transport.envelope_bytes, |transport| {
                transport
                    .result_max_bytes
                    .min(self.transport.envelope_bytes)
            })
    }

    /// Register this exact command identity on the shared Host connection.
    ///
    /// The waiter is installed before submission, so a notice published while
    /// the request is still being admitted is still routed here. Dropping the
    /// guard removes only this waiter; a sibling command or watch is unaffected.
    fn attach_notices(&self, request: &HostRequest) -> Option<ForegroundNotices> {
        let connection = self.connection_for(&request.host_id).ok()?;
        if connection.device_id() != request.device_id {
            return None;
        }
        let (signals, guard, receiver_ready) =
            connection.register_notice(&request.request_id, &request.command_id);
        Some(ForegroundNotices {
            signals,
            _guard: guard,
            receiver_ready,
            last_seen: None,
        })
    }

    /// Register a notice waiter for an already-accepted command identity.
    fn attach_command_notices(
        &self,
        host_id: &str,
        device_id: &str,
        request_id: &str,
        command_id: &str,
    ) -> Option<ForegroundNotices> {
        let connection = self.connection_for(host_id).ok()?;
        if connection.device_id() != device_id {
            return None;
        }
        let (signals, guard, receiver_ready) = connection.register_notice(request_id, command_id);
        Some(ForegroundNotices {
            signals,
            _guard: guard,
            receiver_ready,
            last_seen: None,
        })
    }

    /// Wait for a proven state change. Notices wake the wait; each wake performs
    /// one authoritative read of the original request identity. On an attach or
    /// reconnect the original request is reconciled once. No status polling
    /// loop runs while the receiver stays connected: the one reserved final
    /// authoritative lookup covers a lost terminal notice.
    async fn wait_foreground(
        &self,
        mut notices: Option<&mut ForegroundNotices>,
        request: &HostRequest,
        allow_host_accepted: bool,
        expires_at_unix_ms: Option<i64>,
    ) -> CoreResult<RequestState> {
        let mut budget = self.access.request_timeout();
        if let Some(expires) = expires_at_unix_ms {
            let remaining = expires.saturating_sub(now_unix_ms()).max(0) as u64;
            budget = budget.min(Duration::from_millis(remaining));
        }
        let final_reserve = FINAL_LOOKUP_RESERVE.min(budget);
        let deadline = Instant::now() + budget;

        // Reconcile once on attach, before waiting on notifications. An
        // identity mismatch is a security failure, never another request.
        // A transient transport error falls through into the wait/recovery loop.
        match self.read_authoritative(request, deadline).await {
            Ok(state) => {
                self.access.validate_request_state(request, &state)?;
                if state_is_proven(&state, allow_host_accepted)? {
                    return Ok(state);
                }
            }
            Err(error) if read_is_transient(&error) => {}
            Err(error) => return Err(error.into()),
        }
        let mut recovery_attempt = 0u32;
        let mut receiver_ready = notices.as_ref().is_some_and(|watch| watch.receiver_ready);
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            if remaining <= final_reserve {
                break;
            }
            let slice = (remaining - final_reserve).min(Duration::from_secs(2));
            let mut read_now = false;
            if receiver_ready {
                match notices.as_mut() {
                    Some(watch) => {
                        match tokio::time::timeout(slice, watch.signals.recv()).await {
                            Ok(Some(NoticeEvent::Notice(notice))) => {
                                read_now = watch.accept(&notice, request);
                            }
                            // A reconnect binds a fresh advertisement;
                            // reconcile the original identity once more.
                            Ok(Some(NoticeEvent::Reconnected)) => read_now = true,
                            Ok(None) => break,
                            // A connected receiver with no notice performs no
                            // status fetch; the final lookup covers a lost one.
                            Err(_) => {}
                        }
                    }
                    None => break,
                }
            } else {
                // Before the first successful subscription there is no
                // notification path. Bounded recovery uses widening backoff,
                // never a fixed poll loop.
                match notices.as_mut() {
                    Some(watch) => match tokio::time::timeout(slice, watch.signals.recv()).await {
                        Ok(Some(NoticeEvent::Reconnected)) => {
                            receiver_ready = true;
                            read_now = true;
                        }
                        Ok(Some(NoticeEvent::Notice(notice))) => {
                            receiver_ready = true;
                            read_now = watch.accept(&notice, request);
                        }
                        Ok(None) => break,
                        Err(_) => {
                            if recovery_attempt < 4 {
                                let backoff = Duration::from_millis(100 * (1 << recovery_attempt));
                                tokio::time::sleep(backoff.min(remaining - final_reserve)).await;
                                recovery_attempt = recovery_attempt.saturating_add(1);
                                read_now = true;
                            }
                        }
                    },
                    None => {
                        if recovery_attempt < 4 {
                            let backoff = Duration::from_millis(100 * (1 << recovery_attempt));
                            tokio::time::sleep(backoff.min(remaining - final_reserve)).await;
                            recovery_attempt = recovery_attempt.saturating_add(1);
                            read_now = true;
                        } else {
                            tokio::time::sleep(slice).await;
                        }
                    }
                }
            }
            if !read_now {
                continue;
            }
            match self.read_authoritative(request, deadline).await {
                Ok(next) => {
                    self.access.validate_request_state(request, &next)?;
                    if state_is_proven(&next, allow_host_accepted)? {
                        return Ok(next);
                    }
                }
                Err(error) if read_is_transient(&error) => {
                    if error.quota_exhausted() {
                        // Back off by the server hint, inside the time left
                        // before the reserved final lookup.
                        let headroom = deadline
                            .saturating_duration_since(Instant::now())
                            .saturating_sub(final_reserve);
                        tokio::time::sleep(quota_pause(&error).min(headroom)).await;
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }

        // Spend exactly one final authoritative lookup before reporting an
        // unconfirmed wait, even while WebSocket stayed connected. Lane
        // acquisition may wait for the next subscribed generation, bounded by
        // the reserved final-lookup window.
        let final_deadline = Instant::now() + final_reserve.max(Duration::from_millis(250));
        match self.read_authoritative(request, final_deadline).await {
            Ok(next) => {
                self.access.validate_request_state(request, &next)?;
                if state_is_proven(&next, allow_host_accepted)? {
                    Ok(next)
                } else {
                    Err(CoreError::Timeout)
                }
            }
            Err(error) if read_is_transient(&error) => Err(CoreError::Timeout),
            Err(error) => Err(error.into()),
        }
    }

    /// The live WS request lane for a Host, when its shared connection is
    /// running. Production always takes this path; fixtures without a
    /// connection keep exercising the provisioning client.
    fn request_lane_for(&self, host_id: &str) -> Option<RequestLaneClient> {
        self.connection_for(host_id)
            .ok()
            .and_then(|c| c.request_lane())
            .filter(RequestLaneClient::is_ready)
    }

    /// The durable request lane is not ready. Production has one transport:
    /// submit and reads wait for the next subscribed generation of the shared
    /// connection within the remaining request budget.
    fn lane_unavailable() -> AccessError {
        AccessError::transport("the host request lane is not ready")
    }

    /// The absolute deadline for one command-lane operation: the request's own
    /// lifetime, capped by the transport request timeout.
    fn lane_deadline(&self, request: &HostRequest) -> Instant {
        let remaining = request
            .expires_at_unix_ms
            .saturating_sub(now_unix_ms())
            .max(0) as u64;
        Instant::now()
            + self
                .access
                .request_timeout()
                .min(Duration::from_millis(remaining))
    }

    /// Resolve the live request lane, waiting for the next subscribed
    /// generation of the shared connection when it is reconnecting. Waiting is
    /// bounded by `deadline`; a Host with no connection entry at all still
    /// fails fast.
    async fn request_lane_within(
        &self,
        host_id: &str,
        deadline: Instant,
    ) -> Result<RequestLaneClient, AccessError> {
        let connection = self
            .connection_for(host_id)
            .map_err(|_| Self::lane_unavailable())?;
        connection.wait_request_lane(deadline).await
    }

    async fn submit_on_lane(
        &self,
        request: &HostRequest,
        deadline: Instant,
    ) -> Result<SubmittedReceipt, AccessError> {
        match self.request_lane_within(&request.host_id, deadline).await {
            Ok(lane) => {
                let receipt = lane.submit(request).await?;
                let duplicate = DomainStatus::from_proto(receipt.status)
                    == Some(DomainStatus::Rejected)
                    && !receipt.command_id.is_empty();
                Ok(if duplicate {
                    SubmittedReceipt::DuplicateRejected(receipt)
                } else {
                    SubmittedReceipt::Receipt(receipt)
                })
            }
            Err(error) if self.connections.is_none() => {
                #[cfg(any(test, feature = "test-support"))]
                {
                    let _ = error;
                    self.access
                        .submit_request(&request.host_id, request)
                        .await
                        .map(SubmittedReceipt::Receipt)
                }
                #[cfg(not(any(test, feature = "test-support")))]
                {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn read_authoritative(
        &self,
        request: &HostRequest,
        deadline: Instant,
    ) -> Result<RequestState, AccessError> {
        match self.request_lane_within(&request.host_id, deadline).await {
            Ok(lane) => lane.read(&request.request_id).await,
            Err(error) if self.connections.is_none() => {
                #[cfg(any(test, feature = "test-support"))]
                {
                    let _ = error;
                    self.access.read_request_authoritative(request).await
                }
                #[cfg(not(any(test, feature = "test-support")))]
                {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn read_with_limit(
        &self,
        host_id: &str,
        request_id: &str,
        limit: u64,
    ) -> Result<RequestState, AccessError> {
        match self.request_lane_for(host_id) {
            Some(lane) => lane.read(request_id).await,
            #[cfg(any(test, feature = "test-support"))]
            None => self.access.get_request_with_limit(request_id, limit).await,
            #[cfg(not(any(test, feature = "test-support")))]
            None => {
                let _ = limit;
                Err(Self::lane_unavailable())
            }
        }
    }

    async fn submit(&self, request: &HostRequest) -> Result<SubmittedReceipt, SubmitFailure> {
        let deadline = self.lane_deadline(request);
        let mut last_error = None;
        let mut definitely_unsent = true;
        for _ in 0..MAX_SUBMIT_ATTEMPTS {
            match self.submit_on_lane(request, deadline).await {
                Ok(submitted) => {
                    if !receipt_matches_request(submitted.receipt(), request) {
                        return Err(SubmitFailure {
                            error: CoreError::Security("request receipt identity mismatch".into()),
                            definitely_unsent: false,
                        });
                    }
                    return Ok(submitted);
                }
                Err(error) if error.is_retryable_transport() => {
                    definitely_unsent &= error.definitely_not_sent();
                    last_error = Some(error);
                    // The next attempt waits for the next subscribed generation
                    // inside the same request deadline; there is no fixed
                    // fail-fast sleep window.
                }
                // A quota block was refused before Access stored anything for
                // this attempt, so repeating it would only repeat the refusal.
                // Fail the submission now; the caller keeps its draft and
                // decides when to try again after the reset.
                Err(error) if error.quota_exhausted() => {
                    return Err(SubmitFailure {
                        error: error.into(),
                        definitely_unsent,
                    });
                }
                // 409 came from the retired HTTP lane; the WS request lane reports
                // idempotent resubmission through the receipt instead. Kept for
                // the cfg(test) HTTP path only.
                Err(error) if error.status == Some(409) => {
                    definitely_unsent = false;
                    // The previous attempt may have reached Access before the
                    // connection failed. Read the same request id back.
                    let result_limit = request
                        .transport
                        .as_ref()
                        .map_or(self.transport.envelope_bytes, |value| {
                            value.result_max_bytes
                        });
                    if let Ok(state) = self
                        .read_with_limit(&request.host_id, &request.request_id, result_limit)
                        .await
                    {
                        if let Err(error) = self.access.validate_request_state(request, &state) {
                            return Err(SubmitFailure {
                                error,
                                definitely_unsent: false,
                            });
                        }
                        return Ok(SubmittedReceipt::Receipt(RequestReceipt {
                            request_id: state.request_id,
                            status: state.status,
                            command_id: state.command_id,
                            expires_at_unix_ms: state.expires_at_unix_ms,
                            error_code: state.error_code,
                        }));
                    }
                    last_error = Some(error);
                    break;
                }
                Err(error) => {
                    return Err(SubmitFailure {
                        error: error.into(),
                        definitely_unsent: false,
                    });
                }
            }
        }
        Err(SubmitFailure {
            error: last_error
                .map(CoreError::from)
                .unwrap_or_else(|| CoreError::Unavailable("Access request failed".into())),
            definitely_unsent,
        })
    }
}

/// A query may be reissued after a connection replacement only when replaying
/// it is safe. Writes and answer submissions keep their single attempt.
fn safe_query_to_retry(payload: &RequestPayload) -> bool {
    use whalerein_proto::request_payload::Payload;
    matches!(
        payload.payload.as_ref(),
        Some(
            Payload::ListSessions(_)
                | Payload::GetSession(_)
                | Payload::GetApproval(_)
                | Payload::GetCommandResult(_)
                | Payload::Ping(_)
                | Payload::ListApprovals(_)
                | Payload::ReadHistory(_)
                | Payload::WatchSession(_)
                | Payload::CheckVersions(_)
                | Payload::UnwatchSession(_)
                | Payload::ReadMessageReply(_)
                | Payload::GetHostCapabilities(_)
                | Payload::GetRuntimeSnapshot(_)
                | Payload::ListModels(_)
                | Payload::ReadSessionModel(_)
                | Payload::WaitSession(_)
                | Payload::CancelSessionWait(_)
                | Payload::ReadWaitState(_)
                | Payload::ReadPendingQueue(_)
                | Payload::ListQuestions(_)
                | Payload::GetQuestion(_)
                | Payload::ListDirectory(_)
                | Payload::SearchWorkspaceFiles(_)
                | Payload::ListComposerCommands(_)
        )
    )
}

/// Only `WaitSession` owns its timeout; every other query uses the transport
/// reply budget. `ReadWaitState` is a quick read, not a long poll.
fn query_policy(wait_deadline: Option<Instant>) -> QueryPolicy {
    if wait_deadline.is_some() {
        QueryPolicy::CallerDeadline
    } else {
        QueryPolicy::Read {
            attempt_budget: QUERY_ATTEMPT_BUDGET,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_request(
    request_id: &str,
    host_id: &str,
    device_id: &str,
    kind: RequestKind,
    command_id: &str,
    payload_digest: Vec<u8>,
    expires_at_unix_ms: i64,
    channel_id: &str,
    body: Vec<u8>,
) -> HostRequest {
    HostRequest {
        request_id: request_id.to_owned(),
        host_id: host_id.to_owned(),
        device_id: device_id.to_owned(),
        kind: kind as i32,
        command_id: command_id.to_owned(),
        payload_digest,
        expires_at_unix_ms,
        relay_version: crate::access::transport::RELAY_EPOCH_V6,
        trace_id: random_id(16),
        protocol_version: PROTOCOL_VERSION,
        channel_id: channel_id.to_owned(),
        body,
        body_reference: None,
        transport: None,
        connection_ref: String::new(),
        grant_generation: 0,
        enrollment_generation: 0,
        device_session_id: String::new(),
        proof_expected: false,
    }
}

// Access adds its own hop metadata before forwarding the complete authenticated
// envelope. Reject the actual encoded size before journaling or I/O.
fn ensure_forwardable_with(request: &HostRequest, limit: u64) -> CoreResult<()> {
    crate::access::transport::validate_request_representation(request).map_err(CoreError::from)?;
    if request.encoded_len() as u64 > limit {
        return Err(CoreError::Api {
            code: Some(ErrorCode::PayloadTooLarge),
            message: "logical request exceeds transport budget".into(),
        });
    }
    Ok(())
}

#[cfg(test)]
fn ensure_forwardable(request: &HostRequest) -> CoreResult<()> {
    ensure_forwardable_with(
        request,
        crate::access::transport::TransportBudget::default().envelope_bytes,
    )
}

impl CommandService {
    fn ensure_forwardable(&self, request: &HostRequest) -> CoreResult<()> {
        ensure_forwardable_with(request, self.outbound_envelope_bytes)
    }
}

/// Encode an `EncryptedFrame` body, exposed for tests and tooling.
#[cfg(test)]
pub fn encode_encrypted_frame(frame: &whalerein_proto::EncryptedFrame) -> Vec<u8> {
    encode_frame(frame)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod host_tests;

#[cfg(test)]
mod directional_budget_tests;

#[cfg(test)]
mod relay_command_tests;
