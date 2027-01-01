use super::*;

impl HostRouter {
    pub async fn handle(&self, request: HostRequest) -> Option<HostResult> {
        self.sync_channel_authority();
        self.ensure_maintenance();
        if validate_id(IdKind::Request, &request.request_id).is_err() {
            return None;
        }
        let kind = match RequestKind::try_from(request.kind) {
            Ok(kind) => kind,
            Err(_) => {
                // A kind this build does not know (for example one added by a
                // newer Access/Core) is a deterministic protocol error. Dropping
                // the frame would leave Access retrying it until the request
                // deadline and present a timeout instead of a definite
                // rejection, so answer like the UNSPECIFIED kind does.
                return Some(self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "unsupported request kind",
                ));
            }
        };
        if kind == RequestKind::AccessReady {
            return None;
        }
        if request.protocol_version != APPLICATION_PROTOCOL {
            return Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::ProtocolVersionIncompatible,
                "application protocol mismatch",
            ));
        }
        if request.relay_version != relay_version() {
            return Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::ProtocolVersionIncompatible,
                "relay epoch is not 6",
            ));
        }
        if request.host_id != self.host_id {
            return Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Forbidden,
                "host mismatch",
            ));
        }
        let valid_scope = validate_id(IdKind::Host, &request.host_id).is_ok()
            && (request.device_id.is_empty()
                || validate_id(IdKind::Device, &request.device_id).is_ok())
            && (request.channel_id.is_empty()
                || validate_id(IdKind::Channel, &request.channel_id).is_ok())
            && validate_id(IdKind::Command, &request.command_id).is_ok();
        if !valid_scope {
            return Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::InvalidArgument,
                "request scope contains an invalid identifier",
            ));
        }
        // The relay's frame deadline is advisory to us: the Host
        // enforces the actual application deadline independently so a packet
        // already in flight at the deadline is never dispatched. Revocation is
        // the exception: an expired notice must still release access.
        if kind != RequestKind::Revocation
            && request_is_expired(request.expires_at_unix_ms, crate::util::now_unix_ms())
        {
            return Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Expired,
                "request expired",
            ));
        }
        let command_id = request.command_id.clone();
        let result = match kind {
            RequestKind::Handshake => Some(self.handshake(request).await),
            RequestKind::Query | RequestKind::Command => Some(self.encrypted(request).await),
            RequestKind::HostClients => Some(self.host_clients(&request)),
            RequestKind::Revocation => Some(self.revocation(request)),
            RequestKind::PairingClaim => Some(self.pairing(request).await),
            RequestKind::PairingAuthorize => Some(self.pairing(request).await),
            RequestKind::Authority => Some(self.authority(request)),
            RequestKind::SessionProof => Some(self.session_proof(request)),
            RequestKind::SelfStatus => Some(self.self_status(&request)),
            RequestKind::AccessReady => None,
            RequestKind::Unspecified => Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::InvalidArgument,
                "unsupported request kind",
            )),
        };
        self.apply_fixture_command_reply_drop(&command_id, kind, result)
    }

    /// Stage one Cloud-issued scoped authority for a managed Device session.
    /// The Host independently verifies the issuer signature and binds it to
    /// this Host before acknowledging it; Access must never treat a rejected
    /// permit as delivered.
    ///
    /// This is the only staging path: the `AUTHORITY` relay request (the
    /// in-channel renewal used by an already-established channel) and the
    /// managed SIGMA-I Msg 1 (`ChannelHello.scoped_authority`) both call it, so
    /// their verification, scope and supersede rules cannot drift. `device_id`
    /// is the authenticated Device the permit must be issued for; the Session
    /// scope is checked against the permit's own `session_id`, exactly as the
    /// relay path always did.
    pub(super) fn stage_scoped_authority(
        &self,
        device_id: &str,
        raw: &[u8],
    ) -> Result<whalerein_proto::ScopedAuthority, (ErrorCode, &'static str)> {
        use whalerein_proto::ScopedAuthority;
        let authority = ScopedAuthority::decode(raw)
            .map_err(|_| (ErrorCode::InvalidArgument, "authority payload invalid"))?;
        let route = self
            .cloud_route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(route) = route else {
            return Err((ErrorCode::Unavailable, "cloud route is unavailable"));
        };
        // A staged permit may only be used by the exact Host, Device, App
        // session, workspace, service and serving route this process owns.
        // The signature proves Central issued it; this check proves it was
        // issued *for here*.
        let now = crate::util::now_unix_ms();
        if !authority_scope_matches(
            &self.host_id,
            &authority,
            &route,
            device_id,
            &authority.session_id,
        ) || authority.expires_at_unix_ms <= now
            || authority.issued_at_unix_ms <= 0
            || authority.issued_at_unix_ms > now + 5_000
            || now.saturating_sub(authority.issued_at_unix_ms) > 300_000
        {
            return Err((ErrorCode::Unauthorized, "authority scope invalid"));
        }
        let Some(key) = *self
            .authority_public_key
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        else {
            return Err((
                ErrorCode::Unavailable,
                "authority verification key is unavailable",
            ));
        };
        let canonical = authority_canonical(&authority);
        let Ok(signature) = <[u8; 64]>::try_from(authority.signature.as_slice()) else {
            return Err((ErrorCode::Unauthorized, "authority signature invalid"));
        };
        let Ok(key) = ed25519_dalek::VerifyingKey::from_bytes(&key) else {
            return Err((ErrorCode::Unavailable, "authority verification key invalid"));
        };
        if key
            .verify_strict(
                canonical.as_bytes(),
                &ed25519_dalek::Signature::from_bytes(&signature),
            )
            .is_err()
        {
            return Err((ErrorCode::Unauthorized, "authority signature rejected"));
        }
        let mut staged = self
            .session_authorities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(current) = staged.get(&authority.session_id) {
            // The App-session proof key is bound at session creation and is
            // immutable for the session (`ScopedAuthority.session_proof_public_key`;
            // WIRE Authority: "A renewal never replaces the proof key"). Checked
            // before duplicate/supersede handling so neither a re-signed copy of
            // a permit nor a newer permit can rebind an established session to a
            // different App-session key.
            if current.session_proof_public_key != authority.session_proof_public_key {
                return Err((ErrorCode::Unauthorized, "authority proof key changed"));
            }
            // Idempotent re-staging: Access redelivers a request until its reply
            // is acknowledged, and a retransmitted SIGMA-I Msg 1 carries the
            // same permit again. A duplicate is a successful no-op, not
            // "authority superseded". Duplicate identity is the Cloud-minted
            // `authority_id` when both sides carry one, otherwise byte-identical
            // canonical content (the signature is not part of the canonical
            // text, so a re-signed copy is still the same permit).
            let duplicate = (!authority.authority_id.is_empty()
                && current.authority_id == authority.authority_id)
                || authority_canonical(current) == canonical;
            if duplicate {
                return Ok(current.clone());
            }
            // Only a genuinely older permit is superseded. An equal `issued_at`
            // with a different `authority_id` is a legitimate re-issue within the
            // same clock tick and replaces the entry; a newer permit always does.
            if current.issued_at_unix_ms > authority.issued_at_unix_ms {
                return Err((ErrorCode::Unauthorized, "authority superseded"));
            }
        }
        staged.insert(authority.session_id.clone(), authority.clone());
        Ok(authority)
    }

    /// `POST /v1/hosts/{host_id}/authority` (in-channel renewal).
    ///
    /// Kept for one release as the renewal path for an already-established
    /// channel. Both the verification and the staging live in
    /// [`Self::stage_scoped_authority`], the same method managed SIGMA-I Msg 1
    /// uses.
    pub(crate) fn authority(&self, request: HostRequest) -> HostResult {
        match self.stage_scoped_authority(&request.device_id, &request.body) {
            Ok(_) => self.reply_empty(&request, OnlineStatus::Succeeded),
            Err((code, detail)) => self.reply(&request, OnlineStatus::Rejected, code, detail),
        }
    }

    /// Deprecated: `POST /v1/sessions/{session_id}/proof` relay.
    ///
    /// Managed sessions now prove the App-session key inside the encrypted,
    /// Device-signed SIGMA-I Msg 3 (`ChannelFinish.session_proof`), so this
    /// handler can no longer grant anything. It only keeps acknowledging older
    /// Access builds that still relay a post-handshake proof, without the Host
    /// verifying signature, transcript binding or expiry. Remove it once Core
    /// stops posting the proof.
    pub(crate) fn session_proof(&self, request: HostRequest) -> HostResult {
        if whalerein_proto::SessionProof::decode(request.body.as_slice()).is_err() {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::InvalidArgument,
                "session proof payload invalid",
            );
        }
        self.reply_empty(&request, OnlineStatus::Succeeded)
    }

    /// A command retry can arrive on a replacement Host connection before the
    /// Device channel has been reinstalled. The previous connection may already
    /// have executed the command, so a missing channel is a pre-dispatch
    /// transport condition, never a terminal rejection. Consult the durable
    /// journal: an in-progress or already-unknown command keeps its duplicate
    /// answer, and every other case returns the structured retryable
    /// `channel_replaced` classification so Access keeps the request ambiguous
    /// until its bounded retry budget is exhausted.
    fn command_channel_unavailable(&self, request: &HostRequest, device: &DeviceId) -> HostResult {
        let command_id = if request.command_id.is_empty() {
            request.request_id.as_str()
        } else {
            request.command_id.as_str()
        };
        match self.hub.command_result(device, command_id) {
            Ok(Some(row)) => match row.state {
                crate::store::JournalState::Admitted => self.reply(
                    request,
                    OnlineStatus::HostAccepted,
                    ErrorCode::Conflict,
                    "operation is still in progress",
                ),
                crate::store::JournalState::Unknown => self.reply(
                    request,
                    OnlineStatus::Unknown,
                    ErrorCode::Unavailable,
                    "operation outcome is uncertain",
                ),
                _ => self.reply(
                    request,
                    OnlineStatus::Rejected,
                    ErrorCode::ChannelReplaced,
                    LEGACY_CHANNEL_NOT_INSTALLED_DETAIL,
                ),
            },
            _ => self.reply(
                request,
                OnlineStatus::Rejected,
                ErrorCode::ChannelReplaced,
                LEGACY_CHANNEL_NOT_INSTALLED_DETAIL,
            ),
        }
    }

    pub(crate) async fn encrypted(&self, request: HostRequest) -> HostResult {
        if request_is_expired(request.expires_at_unix_ms, crate::util::now_unix_ms()) {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Expired,
                "request expired",
            );
        }
        let mut body = request.body.clone();
        if body.is_empty() {
            let Some(reference) = request.body_reference.as_ref() else {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "request has no body",
                );
            };
            let Some(access) = self.access() else {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::Unavailable,
                    "referenced bodies are not configured",
                );
            };
            body = match access.fetch_relay_object(reference, &self.identity).await {
                Ok(bytes) => bytes,
                // Every referenced-body integrity failure shares the raw-stream
                // classification: an over-long body, a length or digest
                // mismatch reported by an S3 download plan, or a plan that
                // contradicts the reference is a terminal invalid argument,
                // not a transient unavailability.
                Err(AccessError::BodyTooLarge) => {
                    let message = if reference.ciphertext_bytes == 0 {
                        "referenced body exceeds the Host limit"
                    } else {
                        "referenced body length mismatch"
                    };
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::InvalidArgument,
                        message,
                    );
                }
                Err(AccessError::BodyMismatch) => {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::InvalidArgument,
                        "referenced body length or digest mismatch",
                    )
                }
                Err(AccessError::InvalidBody) => {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::InvalidArgument,
                        "referenced body or download plan is invalid",
                    )
                }
                Err(_) => {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Unavailable,
                        "referenced body is unavailable",
                    )
                }
            };
            if !reference.sha256.is_empty() {
                use sha2::Digest as _;
                let mut hasher = sha2::Sha256::new();
                hasher.update(&body);
                if hasher.finalize().as_slice() != reference.sha256.as_slice() {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::InvalidArgument,
                        "referenced body digest mismatch",
                    );
                }
            }
            if reference.ciphertext_bytes != 0 && reference.ciphertext_bytes as usize != body.len()
            {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "referenced body length mismatch",
                );
            }
        }
        let device = match DeviceId::parse(request.device_id.clone()) {
            Ok(device) => device,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "device id invalid",
                );
            }
        };
        if self.device_revoked(&device, request.grant_generation) {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Forbidden,
                "device revoked",
            );
        }
        // A managed App session that expects a proof is authorized only by an
        // installed, unexpired Cloud-signed authority for this exact Host,
        // Device, session, route and workspace. This runs before decrypting
        // the frame or touching any Hub state.
        if request.proof_expected {
            let denied = |detail: &str| {
                self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::Unauthorized,
                    detail,
                )
            };
            let session_id = request.device_session_id.trim();
            if session_id.is_empty() {
                return denied("session authority required");
            }
            let authority = self
                .session_authorities
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(session_id)
                .cloned();
            let Some(authority) = authority else {
                return denied("session authority required");
            };
            if request_is_expired(authority.expires_at_unix_ms, crate::util::now_unix_ms()) {
                return denied("session authority expired");
            }
            let route = self
                .cloud_route
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let Some(route) = route else {
                return denied("session authority is not bound to a route");
            };
            if !authority_scope_matches(
                &self.host_id,
                &authority,
                &route,
                &request.device_id,
                session_id,
            ) {
                return denied("session authority scope mismatch");
            }
        }
        let kind = RequestKind::try_from(request.kind).unwrap_or(RequestKind::Query);
        let channel = match self.channel_registry.open_channel(
            &request.channel_id,
            &request.device_id,
            crate::util::now_unix_ms(),
        ) {
            Ok(channel) => channel,
            Err(RegistryError::UnknownChannel) if kind == RequestKind::Command => {
                return self.command_channel_unavailable(&request, &device);
            }
            Err(error) => {
                let (code, detail) = channel_error(error);
                return self.reply(&request, OnlineStatus::Rejected, code, &detail);
            }
        };
        let frame = match EncryptedFrame::decode(body.as_slice()) {
            Ok(frame) => frame,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "body is not an EncryptedFrame",
                )
            }
        };
        let aad = request_aad(&RequestAad {
            request_id: &request.request_id,
            host_id: &request.host_id,
            device_id: &request.device_id,
            kind,
            command_id: &request.command_id,
            expires_at_unix_ms: request.expires_at_unix_ms,
        });
        let plaintext = match channel.open_request(&frame, &aad) {
            Ok(plaintext) => plaintext,
            Err(CryptoError::RotationRequired | CryptoError::NonceExhausted) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::ChannelReplaced,
                    "channel rotation required",
                );
            }
            Err(CryptoError::Replay | CryptoError::Stale) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "duplicate or stale frame",
                )
            }
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::Unauthorized,
                    "frame authentication failed",
                )
            }
        };
        let payload = match RequestPayload::decode(plaintext.as_slice()) {
            Ok(payload) => payload,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "body is not a RequestPayload",
                )
            }
        };
        // The transient query lane and the durable command lane are not
        // interchangeable: reads, live observation and receipt-less path
        // queries belong to QUERY, while control operations belong to COMMAND.
        // Only the decrypted payload reveals which lane the caller actually
        // used, so enforce the correspondence here, before device activity,
        // journal writes or operation dispatch. Without this a QUERY envelope
        // could carry SendMessage/CreateSession/Fork/ResolveApproval and reach
        // `operation` without passing Access's durable-command admission
        // (payload digest, request row, notices and block checks).
        if let Some(lane) = payload_lane(&payload) {
            if kind != lane.request_kind() {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    lane.kind_mismatch_detail(),
                );
            }
        }
        self.persist_device_activity(&request.device_id, crate::util::now_unix_ms());
        let payload_name = request_payload_name(&payload);
        // The answered dispatch runs under the request's own deadline. A
        // stale client request no longer exists: the admitted journal fences a
        // replay and the adapter releases its native claim on cancellation.
        let response = self.dispatch(&request, &device, payload).await;
        let response = match response {
            Ok(response) => response,
            Err((code, detail)) => {
                if code == ErrorCode::Internal {
                    self.record_internal_dispatch_error(payload_name, &request.trace_id, &detail);
                }
                let mut result =
                    self.reply(&request, OnlineStatus::Failed, code, "operation failed");
                result.error_message = detail;
                return result;
            }
        };
        let sealed = match channel.seal_response(&aad, &response.encode_to_vec()) {
            Ok(frame) => frame,
            Err(CryptoError::RotationRequired | CryptoError::NonceExhausted) => {
                return self.reply(
                    &request,
                    OnlineStatus::Failed,
                    ErrorCode::ChannelReplaced,
                    "channel rotation required",
                );
            }
            Err(_) => {
                self.record_internal_dispatch_error(
                    payload_name,
                    &request.trace_id,
                    "response seal failed",
                );
                return self.reply(
                    &request,
                    OnlineStatus::Failed,
                    ErrorCode::Internal,
                    "response seal failed",
                );
            }
        };
        // A duplicate while the journal is still Admitted is explicitly
        // in-progress (host_accepted); a journal Unknown is an unconfirmed
        // terminal outcome (unknown). Access defers the former and persists
        // the latter without inferring semantics from status+error pairs.
        let in_progress =
            response.payload.is_none() && response.error_code == ErrorCode::Conflict as i32;
        let uncertain =
            response.payload.is_none() && response.error_code == ErrorCode::Unavailable as i32;
        let status = if in_progress {
            OnlineStatus::HostAccepted
        } else if uncertain {
            OnlineStatus::Unknown
        } else {
            OnlineStatus::Succeeded
        };
        let mut result = self.reply_empty(&request, status);
        if in_progress || uncertain {
            result.error_code = response.error_code;
            result.error_message = response.error_detail;
        }
        let sealed_bytes = sealed.encode_to_vec();
        if sealed_bytes.len() > result_inline_limit() {
            if let Some(access) = self.access() {
                let session = String::new();
                let object_expires_at = result_object_expires_at(
                    request.expires_at_unix_ms,
                    crate::util::now_unix_ms(),
                );
                match access
                    .upload_result_object(
                        &sealed_bytes,
                        &self.host_id,
                        &request.device_id,
                        &session,
                        &request.channel_id,
                        &request.request_id,
                        object_expires_at,
                        request.enrollment_generation,
                        &request.connection_ref,
                        &self.identity,
                    )
                    .await
                {
                    Ok(reference) => {
                        result.result_reference = Some(reference);
                        return result;
                    }
                    Err(AccessError::Rejected { status: 413 }) => {
                        return self.reply(
                            &request,
                            OnlineStatus::Failed,
                            ErrorCode::PayloadTooLarge,
                            "result exceeds the Access object limit",
                        );
                    }
                    Err(error) => {
                        let reason = match error {
                            AccessError::Rejected { status } => format!("rejected:{status}"),
                            AccessError::Transport(_) => "transport".to_string(),
                            AccessError::InvalidBody => "invalid_body".to_string(),
                            AccessError::BodyTooLarge => "body_too_large".to_string(),
                            AccessError::BodyMismatch => "body_mismatch".to_string(),
                        };
                        crate::observe::logging::warn(
                            crate::observe::logging::LogFields::new(
                                "transport",
                                "result_object_upload_failed",
                            )
                            .with_error_code(&reason),
                            &format!(
                                "relay result object upload failed ({reason}, bytes={}); falling back to inline",
                                sealed_bytes.len()
                            ),
                        );
                    }
                }
            }
        }
        // An inline result that cannot be published in one transport frame must
        // fail explicitly. Handing an oversized body to the writer makes the
        // frame encode fail, which recycles the relay connection: a
        // deterministic payload failure would surface as a reconnect/timeout
        // loop on every retry of the same request.
        if sealed_bytes.len() > MAX_INLINE_RESULT_BYTES {
            return self.reply(
                &request,
                OnlineStatus::Failed,
                ErrorCode::PayloadTooLarge,
                "result exceeds the transport frame limit",
            );
        }
        result.result_body = sealed_bytes;
        result
    }

    fn record_internal_dispatch_error(&self, payload_name: &str, trace_id: &str, detail: &str) {
        let summary = format!(
            "{payload_name} failed with internal error: {}",
            crate::observe::logging::sanitize_detail(detail)
        );
        let trace_id = (!trace_id.trim().is_empty()).then_some(trace_id);
        if let Some(diagnostics) = self.diagnostics() {
            diagnostics.record_error(
                "request_internal_error",
                ErrorLayer::Router,
                trace_id,
                summary,
            );
            if let Some(metrics) = self.hub_metrics() {
                metrics.record_error();
                metrics.set_recent_errors(diagnostics.len() as u64);
            }
            return;
        }
        let mut fields =
            crate::observe::logging::LogFields::new("router", "request_internal_error")
                .with_error_code("internal");
        if let Some(trace_id) = trace_id {
            fields = fields.with_trace_id(trace_id);
        }
        crate::observe::logging::error(fields, &summary);
    }
}

/// Which encrypted request lane a decrypted [`RequestPayload`] belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PayloadLane {
    /// Transient read / observation / receipt-less path query.
    Query,
    /// Durable control operation with Access command admission and a Host
    /// journal identity.
    Command,
}

impl PayloadLane {
    pub(super) fn request_kind(self) -> RequestKind {
        match self {
            Self::Query => RequestKind::Query,
            Self::Command => RequestKind::Command,
        }
    }

    pub(super) fn kind_mismatch_detail(self) -> &'static str {
        match self {
            Self::Query => "query payload requires query request kind",
            Self::Command => "command payload requires command request kind",
        }
    }
}

/// Classify a decrypted payload as a read/query or a durable control command.
///
/// The split follows the wire contract and Core's own senders: `Commands::query`
/// sends reads, live observation, catalogs and receipt-less path queries
/// (`CreateDirectory` is documented as a query payload even though it creates
/// one directory), while `Commands::control` sends mutations that carry a
/// durable receipt/journal identity. Every `RequestPayload` variant is listed
/// explicitly so adding a payload forces an explicit lane decision.
pub(super) fn payload_lane(payload: &RequestPayload) -> Option<PayloadLane> {
    use request_payload::Payload as P;
    Some(match payload.payload.as_ref()? {
        P::ListSessions(_)
        | P::GetSession(_)
        | P::GetApproval(_)
        | P::GetCommandResult(_)
        | P::Ping(_)
        | P::ListApprovals(_)
        | P::ReadHistory(_)
        | P::WatchSession(_)
        | P::CheckVersions(_)
        | P::UnwatchSession(_)
        | P::ReadMessageReply(_)
        | P::GetHostCapabilities(_)
        | P::ListModels(_)
        | P::ReadSessionModel(_)
        | P::WaitSession(_)
        | P::CancelSessionWait(_)
        | P::ReadWaitState(_)
        | P::ReadPendingQueue(_)
        | P::ListQuestions(_)
        | P::GetQuestion(_)
        | P::CancelQuestionAnswer(_)
        | P::OpenAttachment(_)
        | P::ListSources(_)
        | P::GetRuntimeSnapshot(_)
        | P::ListDirectory(_)
        | P::SearchWorkspaceFiles(_)
        | P::CreateDirectory(_)
        | P::ListComposerCommands(_) => PayloadLane::Query,
        P::SendMessage(_)
        | P::Interrupt(_)
        | P::ResolveApproval(_)
        | P::SelectSessionModel(_)
        | P::CreateSession(_)
        | P::UpdatePendingQueue(_)
        | P::AnswerQuestion(_)
        | P::CancelQuestion(_)
        | P::ForkSession(_) => PayloadLane::Command,
    })
}

pub(super) fn request_payload_name(payload: &RequestPayload) -> &'static str {
    match payload.payload {
        Some(request_payload::Payload::ListSessions(_)) => "list_sessions",
        Some(request_payload::Payload::ListSources(_)) => "list_sources",
        Some(request_payload::Payload::GetRuntimeSnapshot(_)) => "get_runtime_snapshot",
        Some(request_payload::Payload::GetSession(_)) => "get_session",
        Some(request_payload::Payload::GetApproval(_)) => "get_approval",
        Some(request_payload::Payload::GetCommandResult(_)) => "get_command_result",
        Some(request_payload::Payload::SendMessage(_)) => "send_message",
        Some(request_payload::Payload::Interrupt(_)) => "interrupt",
        Some(request_payload::Payload::ResolveApproval(_)) => "resolve_approval",
        Some(request_payload::Payload::Ping(_)) => "ping",
        Some(request_payload::Payload::ListApprovals(_)) => "list_approvals",
        Some(request_payload::Payload::ReadHistory(_)) => "read_history",
        Some(request_payload::Payload::WatchSession(_)) => "watch_session",
        Some(request_payload::Payload::CheckVersions(_)) => "check_versions",
        Some(request_payload::Payload::UnwatchSession(_)) => "unwatch_session",
        Some(request_payload::Payload::ReadMessageReply(_)) => "read_message_reply",
        Some(request_payload::Payload::GetHostCapabilities(_)) => "get_host_capabilities",
        Some(request_payload::Payload::ListModels(_)) => "list_models",
        Some(request_payload::Payload::ReadSessionModel(_)) => "read_session_model",
        Some(request_payload::Payload::SelectSessionModel(_)) => "select_session_model",
        Some(request_payload::Payload::WaitSession(_)) => "wait_session",
        Some(request_payload::Payload::CancelSessionWait(_)) => "cancel_session_wait",
        Some(request_payload::Payload::ReadWaitState(_)) => "read_wait_state",
        Some(request_payload::Payload::CreateSession(_)) => "create_session",
        Some(request_payload::Payload::ReadPendingQueue(_)) => "read_pending_queue",
        Some(request_payload::Payload::UpdatePendingQueue(_)) => "update_pending_queue",
        Some(request_payload::Payload::ListQuestions(_)) => "list_questions",
        Some(request_payload::Payload::GetQuestion(_)) => "get_question",
        Some(request_payload::Payload::AnswerQuestion(_)) => "answer_question",
        Some(request_payload::Payload::CancelQuestion(_)) => "cancel_question",
        Some(request_payload::Payload::CancelQuestionAnswer(_)) => "cancel_question_answer",
        Some(request_payload::Payload::ForkSession(_)) => "fork_session",
        Some(request_payload::Payload::OpenAttachment(_)) => "open_attachment",
        Some(request_payload::Payload::ListDirectory(_)) => "list_directory",
        Some(request_payload::Payload::SearchWorkspaceFiles(_)) => "search_workspace_files",
        Some(request_payload::Payload::CreateDirectory(_)) => "create_directory",
        Some(request_payload::Payload::ListComposerCommands(_)) => "list_composer_commands",
        None => "unspecified",
    }
}

/// Upper bound for a sealed result published inline. The transport frame bound
/// is 1 MiB; the envelope (channel, correlation, protobuf tags) is reserved out
/// of it so an accepted inline body always encodes into one publishable frame.
const MAX_INLINE_RESULT_BYTES: usize = (1 << 20) - 8 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_two_payload_names_are_stable() {
        use request_payload::Payload;
        let cases = [
            (
                Payload::ListDirectory(whalerein_proto::ListDirectory::default()),
                "list_directory",
            ),
            (
                Payload::SearchWorkspaceFiles(whalerein_proto::SearchWorkspaceFiles::default()),
                "search_workspace_files",
            ),
            (
                Payload::CreateDirectory(whalerein_proto::CreateDirectory::default()),
                "create_directory",
            ),
            (
                Payload::ListComposerCommands(whalerein_proto::ListComposerCommands::default()),
                "list_composer_commands",
            ),
        ];
        for (payload, expected) in cases {
            let request = RequestPayload {
                payload: Some(payload),
            };
            assert_eq!(request_payload_name(&request), expected);
        }
        assert_eq!(
            request_payload_name(&RequestPayload::default()),
            "unspecified"
        );
    }
}
