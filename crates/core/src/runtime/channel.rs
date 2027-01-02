//! Hybrid SIGMA-I channel establishment over `HostRequest{kind=HANDSHAKE}`.

use prost::Message;
use whalerein_proto::{
    request_payload::Payload, Capability, CapabilitySet, ChannelFinish, ChannelHello, ChannelReady,
    ErrorCode, HostRequest, RequestKind, RequestPayload,
};

use super::{HandshakePhase, Runtime};
use crate::access::{transport, AccessClient};
use crate::api::{Cancellation, CoreError, CoreResult, OnlineStatus};
use crate::connection::{HostConnection, QueryPolicy};
use crate::diagnostics::journal::{DiagnosticKind, Diagnostics};
use crate::pairing::{default_capabilities, PROTOCOL_VERSION};
use crate::security::{channel_prologue, SecureChannel, StaticIdentity};
use crate::sync::SyncState;
use crate::util::{now_unix_ms, random_id};
use whalerein_crypto::{EphemeralSeed, Initiator};

pub const HANDSHAKE_TIMEOUT_MS: i64 = 30_000;

/// The signed material a managed handshake carries in SIGMA-I messages 1 and 3.
///
/// `raw` is the exact serialized `ScopedAuthority` bytes that Central signed and
/// the Host stages from `ChannelHello.scoped_authority`. The proof window comes
/// from that same signed message, never from the Device clock: Device and Host
/// are different machines, so a skewed Device clock must not be able to fail an
/// otherwise valid handshake. `proof_key` is resolved before message 1, so an
/// inconsistent managed session fails before the Host holds a pending
/// handshake.
#[derive(Clone, Copy)]
pub(crate) struct ChannelAuthority<'a> {
    pub raw: &'a [u8],
    pub issued_at_unix_ms: i64,
    pub expires_at_unix_ms: i64,
    pub proof_key: &'a crate::access::http::SessionProofKey,
}

/// Ensure a channel exists, optionally forcing a fresh handshake.
///
/// A reconnect always creates a new channel and discards the old one, so old
/// ciphertext can never be opened with the new keys.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub async fn ensure_channel(
    runtime: &Runtime,
    access: &AccessClient,
    identity: &StaticIdentity,
    host_id: &str,
    device_id: &str,
    force_new: bool,
    expected_fingerprint: Option<&str>,
    grant_id: Option<&str>,
) -> CoreResult<SecureChannel> {
    ensure_channel_with(
        runtime,
        access,
        identity,
        None,
        host_id,
        device_id,
        force_new,
        expected_fingerprint,
        grant_id,
        None,
    )
    .await
}

/// Establish the channel over the shared Host connection owner.
///
/// The caller must already have waited for the authorized subscription, so the
/// Noise messages travel on the same WebSocket query/reply lane as session work.
/// The resulting channel is bound to the WebSocket connection generation that
/// carried the negotiation; a replacement during negotiation never installs
/// the old channel.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn ensure_channel_on(
    runtime: &Runtime,
    access: &AccessClient,
    identity: &StaticIdentity,
    connection: &std::sync::Arc<HostConnection>,
    host_id: &str,
    device_id: &str,
    force_new: bool,
    expected_fingerprint: Option<&str>,
    grant_id: Option<&str>,
    authority: Option<ChannelAuthority<'_>>,
) -> CoreResult<SecureChannel> {
    ensure_channel_with(
        runtime,
        access,
        identity,
        Some(connection),
        host_id,
        device_id,
        force_new,
        expected_fingerprint,
        grant_id,
        authority,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn ensure_channel_with(
    runtime: &Runtime,
    access: &AccessClient,
    identity: &StaticIdentity,
    connection: Option<&std::sync::Arc<HostConnection>>,
    host_id: &str,
    device_id: &str,
    force_new: bool,
    expected_fingerprint: Option<&str>,
    grant_id: Option<&str>,
    authority: Option<ChannelAuthority<'_>>,
) -> CoreResult<SecureChannel> {
    let stale = force_new.then(|| {
        runtime
            .channel(host_id)
            .map(|channel| channel.channel_id().to_owned())
    });
    ensure_channel_guarded(
        runtime,
        access,
        identity,
        connection,
        host_id,
        device_id,
        force_new,
        stale,
        expected_fingerprint,
        grant_id,
        authority,
    )
    .await
}

/// Refresh only if the channel which failed is still current. If another
/// observation has already reconnected, reuse its replacement.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn ensure_channel_after_on(
    runtime: &Runtime,
    access: &AccessClient,
    identity: &StaticIdentity,
    connection: &std::sync::Arc<HostConnection>,
    host_id: &str,
    device_id: &str,
    stale_channel_id: &str,
    expected_fingerprint: Option<&str>,
    grant_id: Option<&str>,
    authority: Option<ChannelAuthority<'_>>,
) -> CoreResult<SecureChannel> {
    ensure_channel_after_with(
        runtime,
        access,
        identity,
        Some(connection),
        host_id,
        device_id,
        stale_channel_id,
        expected_fingerprint,
        grant_id,
        authority,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn ensure_channel_after_with(
    runtime: &Runtime,
    access: &AccessClient,
    identity: &StaticIdentity,
    connection: Option<&std::sync::Arc<HostConnection>>,
    host_id: &str,
    device_id: &str,
    stale_channel_id: &str,
    expected_fingerprint: Option<&str>,
    grant_id: Option<&str>,
    authority: Option<ChannelAuthority<'_>>,
) -> CoreResult<SecureChannel> {
    ensure_channel_guarded(
        runtime,
        access,
        identity,
        connection,
        host_id,
        device_id,
        true,
        Some(Some(stale_channel_id.to_owned())),
        expected_fingerprint,
        grant_id,
        authority,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn ensure_channel_guarded(
    runtime: &Runtime,
    access: &AccessClient,
    identity: &StaticIdentity,
    connection: Option<&std::sync::Arc<HostConnection>>,
    host_id: &str,
    device_id: &str,
    mut force_new: bool,
    stale_channel_id: Option<Option<String>>,
    expected_fingerprint: Option<&str>,
    grant_id: Option<&str>,
    authority: Option<ChannelAuthority<'_>>,
) -> CoreResult<SecureChannel> {
    let lock = runtime.channel_lock(host_id);
    let _guard = lock.lock().await;
    if runtime.is_revoked() {
        return Err(CoreError::Revoked);
    }
    // A client WebSocket reconnect does not invalidate the channel: the Noise
    // channel is Client<->Hub end-to-end state that the Hub retains across
    // Access transport replacement. Real invalidation signals (Hub presence
    // offline, revocation, `UnknownChannel`) clear the Runtime channel or pass
    // `force_new` explicitly.
    if force_new {
        if let (Some(observed), Some(current)) = (&stale_channel_id, runtime.channel(host_id)) {
            if observed.as_deref() != Some(current.channel_id()) {
                force_new = false;
            }
        }
    }
    if !force_new {
        if let Some(channel) = runtime
            .channel(host_id)
            .filter(|channel| !channel.rotation_required())
        {
            return Ok(channel);
        }
    }

    if runtime.channel(host_id).is_some() {
        runtime.clear_channel(host_id);
    }
    // The channel owns its handshake phase only. Transport reachability is the
    // Host connection's state; two producers of one state machine could only
    // race each other.
    runtime.set_handshake_phase(host_id, HandshakePhase::Msg1Sent);

    let receive_generation = runtime.next_receive_generation();
    match handshake(
        access,
        identity,
        connection,
        host_id,
        device_id,
        expected_fingerprint,
        receive_generation,
        grant_id,
        authority,
    )
    .await
    {
        Ok(established) => {
            // A revocation or connection replacement during the handshake must
            // not install a channel: the caller has to observe the refusal.
            if runtime.is_revoked() {
                runtime.set_handshake_phase(host_id, HandshakePhase::Failed);
                return Err(CoreError::Revoked);
            }
            if let Some(connection) = connection {
                let current = connection.generation();
                if current == 0 || established.connection_generation != Some(current) {
                    runtime.set_handshake_phase(host_id, HandshakePhase::Failed);
                    return Err(CoreError::Unavailable(
                        "device connection was replaced during the handshake".into(),
                    ));
                }
            }
            runtime.set_channel(host_id, established.channel.clone());
            // The capability set is read from `ChannelReady` once, next to the
            // channel it belongs to; gating reads it back from the Runtime.
            runtime.set_capabilities(host_id, established.capabilities);
            runtime.set_routing_version(host_id, established.routing_version);
            runtime.set_channel_receive(
                host_id,
                established.receive,
                established.receive_generation,
            );
            runtime.set_handshake_phase(host_id, HandshakePhase::Complete);
            runtime.set_sync_state(host_id, SyncState::Idle);
            runtime.reset_reconnect(host_id);
            Ok(established.channel)
        }
        Err(error) => {
            runtime.set_handshake_phase(host_id, HandshakePhase::Failed);
            runtime.record_error(error.code());
            Err(error)
        }
    }
}

struct Established {
    channel: SecureChannel,
    /// The capability set the Host advertised in `ChannelReady`. An absent
    /// field decodes to the empty set, which advertises nothing.
    capabilities: CapabilitySet,
    /// Routed-source contract version negotiated by this handshake.
    routing_version: u32,
    receive: crate::access::transport::TransportBudget,
    receive_generation: u64,
    /// WebSocket connection generation that carried Msg 1 and Msg 3 when
    /// negotiated over a shared `HostConnection`.
    connection_generation: Option<u64>,
}

#[allow(clippy::too_many_arguments)]
async fn handshake(
    access: &AccessClient,
    identity: &StaticIdentity,
    connection: Option<&std::sync::Arc<HostConnection>>,
    host_id: &str,
    device_id: &str,
    expected_fingerprint: Option<&str>,
    receive_generation: u64,
    grant_id: Option<&str>,
    authority: Option<ChannelAuthority<'_>>,
) -> CoreResult<Established> {
    // The negotiation id is random and bound into the prologue. The derived
    // application channel id is different and is used for encrypted frames.
    let negotiation_id = random_id(16);
    let prologue = channel_prologue(host_id, device_id, &negotiation_id);
    let grant_id = grant_id
        .filter(|grant| !grant.is_empty())
        .ok_or(CoreError::Unauthorized)?;
    let expected_fingerprint = expected_fingerprint
        .filter(|pin| !pin.is_empty())
        .ok_or(CoreError::Unauthorized)?;

    let local_receive = access.transport_budget();
    let device_receive = local_receive
        .advertisement(receive_generation)
        .map_err(|_| CoreError::Config("invalid local transport receive budget".into()))?;
    let hello = ChannelHello {
        device_id: device_id.to_owned(),
        host_id: host_id.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        capabilities: Some(default_capabilities()),
        client_nonce: random_id(16),
        receive: Some(device_receive),
        grant_id: grant_id.to_owned(),
        routing_version: super::ROUTING_VERSION,
        // The Host only fans out `HostCatalogChanged` frames to channels that
        // advertised this capability. Old clients omit it, so an upgraded
        // Host never sends them a catalog-only `EventPayload` their reader
        // cannot decode.
        catalog_changed_events: true,
        // Filled with the fetched Cloud-signed authority for managed sessions
        // and left empty for standalone/legacy ones.
        scoped_authority: authority
            .map(|authority| authority.raw.to_vec())
            .unwrap_or_default(),
    };
    let (initiator, msg1) = Initiator::start(
        &prologue,
        &hello.encode_to_vec(),
        &EphemeralSeed::generate()?,
    )?;
    let (msg2, msg1_generation) = send_handshake(
        access,
        connection,
        host_id,
        device_id,
        &negotiation_id,
        msg1,
    )
    .await?;

    let authenticated = initiator.receive(&msg2)?;
    let ready = ChannelReady::decode(authenticated.payload())
        .map_err(|_| CoreError::Security("invalid ChannelReady payload".into()))?;
    if ready.protocol_version != PROTOCOL_VERSION {
        return Err(CoreError::ProtocolIncompatible);
    }
    if ready.routing_version > super::ROUTING_VERSION {
        return Err(CoreError::ProtocolIncompatible);
    }
    if ready.host_id != host_id {
        return Err(CoreError::Unauthorized);
    }
    if ready.device_id != device_id {
        return Err(CoreError::Unauthorized);
    }
    if ready.grant_id != grant_id {
        return Err(CoreError::Unauthorized);
    }
    let capabilities = ready.capabilities.unwrap_or_default();
    let (host_receive, host_receive_generation) = ready
        .receive
        .as_ref()
        .ok_or(CoreError::ProtocolIncompatible)
        .and_then(|advertisement| {
            crate::access::transport::TransportBudget::from_advertisement(advertisement)
                .map_err(|_| CoreError::ProtocolIncompatible)
        })?;

    let pin = expected_fingerprint.to_ascii_lowercase();
    let actual = authenticated.peer().fingerprint();
    if pin != actual {
        return Err(CoreError::FingerprintMismatch {
            expected: expected_fingerprint.to_owned(),
            actual,
        });
    }
    // The App-session proof signs the pre-finish transcript (`msg1 || msg2`).
    // The Host recomputes that same hash from its own transcript and verifies
    // the signature against the `session_proof_public_key` of the
    // `ScopedAuthority` staged with message 1. It must never use the post-msg3
    // `handshake_hash`, which is the traffic-key binding instead.
    let pre_finish = authenticated.pre_finish_transcript_hash();
    // A managed Cloud session stages an authority in message 1 and must prove
    // the App session in message 3. A standalone/legacy session stages nothing,
    // so the Host requires the empty payload and never gates on a proof.
    //
    // The signed window is the Cloud-signed authority window, not the Device
    // clock: the Host compares `issued` against *its* clock, so a skewed Device
    // would otherwise fail every managed handshake. `expires` also stays inside
    // the permit the Host staged, so the proof can never outlive it.
    let finish_payload = match authority {
        Some(authority) => {
            let proof = crate::access::http::signed_session_proof(
                authority.proof_key,
                host_id,
                device_id,
                &negotiation_id,
                &pre_finish,
                authority.issued_at_unix_ms,
                authority.expires_at_unix_ms,
            )?;
            ChannelFinish {
                session_proof: proof.encode_to_vec(),
            }
            .encode_to_vec()
        }
        None => Vec::new(),
    };
    let (session, msg3) = authenticated.finish(&pin, identity.signing(), &finish_payload)?;
    let (result, msg3_generation) = send_handshake(
        access,
        connection,
        host_id,
        device_id,
        &negotiation_id,
        msg3,
    )
    .await?;
    if connection.is_some() && (msg1_generation.is_none() || msg3_generation != msg1_generation) {
        return Err(CoreError::Unavailable(
            "device connection was replaced during the handshake".into(),
        ));
    }
    if !result.is_empty() {
        // WIRE: the Msg 3 reply is an empty successful result. A body here is
        // a peer shape mismatch (for example a newer completion variant that
        // an older reader cannot interpret), not a security decision.
        return Err(CoreError::ProtocolIncompatible);
    }

    let channel = SecureChannel::from_keys(session.keys, &negotiation_id, host_id, device_id)?;
    access
        .diagnostics
        .record(DiagnosticKind::SecureChannelEstablished);
    Ok(Established {
        channel,
        capabilities,
        routing_version: ready.routing_version,
        receive: host_receive,
        receive_generation: host_receive_generation,
        connection_generation: msg1_generation,
    })
}

/// Authenticate the exact retained grant over the service-only HTTPS lane.
pub(crate) async fn self_status(
    access: &AccessClient,
    identity: &StaticIdentity,
    host_id: &str,
    device_id: &str,
    grant_id: &str,
    fingerprint: &str,
) -> CoreResult<whalerein_proto::SelfStatus> {
    use whalerein_proto::{EncryptedFrame, SelfStatus, SelfStatusRequest};
    let challenge = crate::util::random_bytes(32);
    let prologue = whalerein_crypto::self_status_prologue(host_id, device_id, grant_id);
    let (initiator, msg1) = Initiator::start(&prologue, &challenge, &EphemeralSeed::generate()?)?;
    let mut request = SelfStatusRequest {
        grant_id: grant_id.to_owned(),
        challenge: challenge.clone(),
        device_id: device_id.to_owned(),
        handshake_frame: msg1,
        finish: false,
    };

    let msg2 = access.self_status_step(host_id, &request).await?;
    if msg2.finish || msg2.grant_id != grant_id || msg2.challenge != challenge {
        return Err(CoreError::Unauthorized);
    }
    let authenticated = initiator.receive(&msg2.handshake_frame)?;
    if authenticated.payload() != challenge {
        return Err(CoreError::Unauthorized);
    }
    let (session, msg3) =
        authenticated.finish(&fingerprint.to_ascii_lowercase(), identity.signing(), &[])?;
    request.handshake_frame = msg3;
    request.finish = true;
    let response = access.self_status_step(host_id, &request).await?;
    if !response.finish || response.grant_id != grant_id || response.challenge != challenge {
        return Err(CoreError::Unauthorized);
    }
    let frame = EncryptedFrame::decode(response.handshake_frame.as_slice())
        .map_err(|_| CoreError::Unauthorized)?;
    let secure = whalerein_crypto::SecureChannel::new(
        whalerein_crypto::ChannelRole::Device,
        hex::encode(&challenge),
        session.keys,
    );
    let bytes = secure.open(b"whalerein/v1/self-status/result", &frame)?;
    let status = SelfStatus::decode(bytes.as_slice()).map_err(|_| CoreError::Unauthorized)?;
    if status.grant_id != grant_id
        || status.challenge != challenge
        || status.active == (status.revoked_at_unix_ms > 0)
    {
        return Err(CoreError::Unauthorized);
    }
    Ok(status)
}

/// The capability a request payload requires on the negotiated channel.
///
/// Discovery and health probes (`Ping`, `GetHostCapabilities`) are never
/// gated: an older peer must still answer them so a client can decide whether
/// a later operation is supported. Session lifecycle commands (create, fork)
/// and model operations are session-scoped, so they require `Sessions`; their
/// finer-grained support is negotiated separately through `HostCapabilities`.
pub fn required_capability(payload: &RequestPayload) -> Option<Capability> {
    match payload.payload.as_ref()? {
        Payload::ListSessions(_)
        | Payload::GetSession(_)
        | Payload::GetCommandResult(_)
        | Payload::CreateSession(_)
        | Payload::ForkSession(_)
        | Payload::ListModels(_)
        | Payload::ReadSessionModel(_)
        | Payload::SelectSessionModel(_) => Some(Capability::Sessions),
        Payload::ReadHistory(_)
        | Payload::WatchSession(_)
        | Payload::CheckVersions(_)
        | Payload::UnwatchSession(_) => Some(Capability::Events),
        Payload::SendMessage(_) | Payload::ReadPendingQueue(_) | Payload::UpdatePendingQueue(_) => {
            Some(Capability::Messages)
        }
        Payload::GetApproval(_)
        | Payload::ResolveApproval(_)
        | Payload::ListApprovals(_)
        | Payload::ListQuestions(_)
        | Payload::GetQuestion(_)
        | Payload::AnswerQuestion(_)
        | Payload::CancelQuestion(_)
        | Payload::CancelQuestionAnswer(_) => Some(Capability::Approvals),
        Payload::Interrupt(_) => Some(Capability::Interrupt),
        Payload::WaitSession(_) | Payload::CancelSessionWait(_) | Payload::ReadWaitState(_) => {
            Some(Capability::Sync)
        }
        // The catalog reveals the checked set and instance labels, so it
        // requires the same read capability as session data. It grants no
        // mutation or approval right by itself.
        Payload::ListSources(_) | Payload::GetRuntimeSnapshot(_) => Some(Capability::Sessions),
        // Remote filesystem reads and directory creation, plus the composer
        // command catalog, are checked against the same read authority as the
        // session inventory. A peer that does not serve the family rejects the
        // payload with `unsupported_capability` instead.
        Payload::ListDirectory(_)
        | Payload::SearchWorkspaceFiles(_)
        | Payload::CreateDirectory(_)
        | Payload::ListComposerCommands(_) => Some(Capability::Sessions),
        Payload::ReadMessageReply(_) => None,
        Payload::OpenAttachment(_) => Some(Capability::Messages),
        Payload::Ping(_) | Payload::GetHostCapabilities(_) => None,
    }
}

/// Reject an operation before submitting it when the channel negotiated
/// without the capability it requires.
pub fn require_payload_capability(
    runtime: &Runtime,
    host_id: &str,
    payload: &RequestPayload,
    diagnostics: &Diagnostics,
) -> CoreResult<()> {
    let Some(required) = required_capability(payload) else {
        return Ok(());
    };
    let advertised = runtime.capabilities(host_id).unwrap_or_default();
    if whalerein_proto::has_capability(&advertised, required) {
        Ok(())
    } else {
        diagnostics.record(DiagnosticKind::CapabilityMissing {
            capability: required.as_str_name(),
        });
        Err(CoreError::Unsupported)
    }
}

async fn send_handshake(
    access: &AccessClient,
    connection: Option<&std::sync::Arc<HostConnection>>,
    host_id: &str,
    device_id: &str,
    negotiation_id: &str,
    body: Vec<u8>,
) -> CoreResult<(Vec<u8>, Option<u64>)> {
    let request = HostRequest {
        request_id: random_id(16),
        host_id: host_id.to_owned(),
        device_id: device_id.to_owned(),
        kind: RequestKind::Handshake as i32,
        command_id: String::new(),
        payload_digest: Vec::new(),
        expires_at_unix_ms: now_unix_ms() + HANDSHAKE_TIMEOUT_MS,
        relay_version: crate::access::transport::RELAY_EPOCH_V6,
        trace_id: access.trace_id().to_owned(),
        protocol_version: PROTOCOL_VERSION,
        channel_id: negotiation_id.to_owned(),
        body,
        body_reference: None,
        transport: None,
        connection_ref: String::new(),
        grant_generation: 0,
        enrollment_generation: 0,
        device_session_id: String::new(),
        proof_expected: false,
    };
    let Some(connection) = connection else {
        #[cfg(any(test, feature = "test-support"))]
        {
            return send_handshake_http(access, request)
                .await
                .map(|body| (body, None));
        }
        #[cfg(not(any(test, feature = "test-support")))]
        {
            return Err(CoreError::Internal(
                "Noise establishment requires the shared host connection".into(),
            ));
        }
    };
    let (result, generation) = connection
        .query_with_generation(&request, &Cancellation::new(), QueryPolicy::CallerDeadline)
        .await?;
    transport::validate_host_result_representation(&result).map_err(CoreError::from)?;
    if result.request_id != request.request_id
        || result.host_id != host_id
        || result.device_id != device_id
        || result.channel_id != negotiation_id
    {
        return Err(CoreError::Security(
            "handshake reply identity mismatch".into(),
        ));
    }
    if result.result_reference.is_some() {
        return Err(CoreError::ProtocolIncompatible);
    }
    match OnlineStatus::from_proto(result.status) {
        Some(OnlineStatus::Succeeded) => Ok((result.result_body, Some(generation))),
        Some(OnlineStatus::HostOffline) => Err(CoreError::HostOffline),
        Some(OnlineStatus::Rejected) => Err(rejection_error(result.error_code)),
        Some(OnlineStatus::Failed)
            if result.error_code == whalerein_proto::ErrorCode::Unavailable as i32 =>
        {
            Err(CoreError::Unavailable(
                "Host presence is unavailable".into(),
            ))
        }
        Some(OnlineStatus::Failed) | Some(OnlineStatus::Unknown) => Err(CoreError::UnknownResult),
        _ => Err(CoreError::Internal("handshake did not complete".into())),
    }
}

/// Test-only handshake over the HTTP request/poll fixture. Production
/// post-pairing Noise establishment always uses `send_handshake` on the shared
/// WebSocket query lane.
#[cfg(any(test, feature = "test-support"))]
async fn send_handshake_http(access: &AccessClient, request: HostRequest) -> CoreResult<Vec<u8>> {
    let receipt = access.submit_request(&request.host_id, &request).await?;
    match OnlineStatus::from_proto(receipt.status) {
        Some(OnlineStatus::HostOffline) => return Err(CoreError::HostOffline),
        Some(OnlineStatus::Rejected) => return Err(CoreError::HostRejected),
        Some(OnlineStatus::Failed) | Some(OnlineStatus::Unknown) => {
            return Err(CoreError::UnknownResult)
        }
        _ => {}
    }

    let state = access.wait_for_request(&request, false).await?;
    match OnlineStatus::from_proto(state.status) {
        Some(OnlineStatus::Succeeded) => {
            // A handshake result is one control envelope; its reference may not
            // declare more than the local envelope budget.
            let body = crate::access::transport::resolve_request_state_body(
                access,
                &state,
                access.transport_budget().envelope_bytes,
            )
            .await
            .map_err(CoreError::from)?;
            Ok(body.unwrap_or_default())
        }
        Some(OnlineStatus::HostOffline) => Err(CoreError::HostOffline),
        Some(OnlineStatus::Rejected) => Err(rejection_error(state.error_code)),
        Some(OnlineStatus::Failed) | Some(OnlineStatus::Unknown) => Err(CoreError::UnknownResult),
        _ => Err(CoreError::Internal("handshake did not complete".into())),
    }
}

/// Preserve a Host rejection's wire error code.
///
/// Collapsing every rejection to [`CoreError::HostRejected`] would erase the
/// stable code/action contract: `revocations_pending` must stay retryable
/// (exit 8), `unauthorized`/`forbidden` must stay reauth (exit 4), and so on.
/// A non-zero code this build does not know can only come from a newer peer,
/// so it is an upgrade contract rather than a generic rejection.
fn rejection_error(error_code: i32) -> CoreError {
    match ErrorCode::try_from(error_code) {
        Ok(ErrorCode::Unspecified) => CoreError::HostRejected,
        Ok(code) => CoreError::Host {
            code: Some(code),
            message: "host rejected the handshake".into(),
        },
        Err(_) => CoreError::ProtocolIncompatible,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::Runtime;

    // The full two-step handshake with a fake Access host lives in the
    // integration-style tests in `api::tests`. These unit tests cover the
    // request shape and state guards without a network.

    #[test]
    fn revoked_runtime_refuses_handshake() {
        let runtime = Runtime::new();
        runtime.revoke();
        let access = AccessClient::new(
            url::Url::parse("http://127.0.0.1:1").unwrap(),
            Some("token".into()),
        )
        .unwrap();
        let identity = StaticIdentity::generate();
        let error = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(ensure_channel(
                &runtime, &access, &identity, "h", "d", false, None, None,
            ))
            .unwrap_err();
        assert!(matches!(error, CoreError::Revoked));
    }
}

#[cfg(test)]
mod fake_host_tests {
    use super::*;
    use crate::api::test_support::FakeAccess;

    fn fixture_authority(access: &FakeAccess) -> (String, String) {
        let host = access.host.lock().unwrap();
        (
            crate::security::fingerprint(host.identity.public_key()).expect("fixture Host key"),
            host.pair_grant_id.clone(),
        )
    }

    #[tokio::test]
    async fn reconnect_always_uses_a_new_channel() {
        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        let client = AccessClient::new(access.url(), Some("device-token".into())).unwrap();
        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        let first = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap();
        assert_eq!(runtime.handshake_phase("host-1"), HandshakePhase::Complete);
        let second = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            true,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap();
        assert_ne!(first.channel_id(), second.channel_id());
        assert_eq!(
            runtime.channel("host-1").unwrap().channel_id(),
            second.channel_id()
        );
        assert_eq!(runtime.reconnect_count("host-1"), 0);
    }

    #[tokio::test]
    async fn handshake_carries_a_validated_receive_advertisement_in_both_directions() {
        use crate::access::transport::{TransportBudget, TransportProfile, TransportSettings};

        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        let compact = TransportBudget::resolve(&TransportSettings {
            profile: TransportProfile::Compact,
            overrides: None,
        })
        .unwrap();
        access.host.lock().unwrap().channel_receive = Some(compact.advertisement(4).unwrap());
        let client = AccessClient::new(access.url(), Some("device-token".into()))
            .unwrap()
            .with_transport_budget(compact);
        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        runtime.set_transport_budget(compact);
        let _channel = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap();
        let hello = access
            .host
            .lock()
            .unwrap()
            .last_hello_receive
            .expect("device receive advertisement");
        assert_eq!(hello.profile, compact.profile.wire() as i32);
        assert_eq!(hello.connection_generation, 1);
        assert_eq!(
            hello.budget.as_ref().unwrap().envelope_bytes,
            compact.envelope_bytes
        );
        let installed = runtime.host_receive("host-1").unwrap();
        assert_eq!(installed, compact);
        assert_eq!(runtime.host_receive_generation("host-1"), Some(4));
    }

    #[tokio::test]
    async fn handshake_advertises_catalog_changed_event_capability() {
        // A new Host only fans out best-effort `HostCatalogChanged` frames to
        // channels whose `ChannelHello` advertised the capability: an old
        // Core client cannot decode a catalog-only `EventPayload` and would
        // end its watch with a terminal security error.
        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        let client = AccessClient::new(access.url(), Some("device-token".into())).unwrap();
        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        let _channel = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap();
        assert!(
            access
                .host
                .lock()
                .unwrap()
                .last_hello_catalog_changed_events,
            "new Core must advertise that it can consume HostCatalogChanged frames"
        );
    }

    #[tokio::test]
    async fn relation_valid_host_overrides_and_independent_generations_are_accepted() {
        use crate::access::transport::{TransportBudget, TransportProfile};

        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        let mut host_receive = TransportBudget::default().advertisement(9).unwrap();
        {
            let budget = host_receive.budget.as_mut().unwrap();
            budget.packet_bytes = 48 * 1024;
            budget.envelope_bytes = 8 * 1024 * 1024;
            budget.bulk_concurrency = 3;
            budget.reserved_bytes = 8 * 1024 * 1024;
            budget.transfer_timeout_ms = 60_000;
        }
        access.host.lock().unwrap().channel_receive = Some(host_receive);
        let client = AccessClient::new(access.url(), Some("device-token".into())).unwrap();
        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        let _first = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap();

        // The local Hello leg is scoped to the Noise channel and starts its own
        // monotonic generation. The Host's ChannelReady leg is independent.
        let hello = access
            .host
            .lock()
            .unwrap()
            .last_hello_receive
            .expect("device receive advertisement");
        assert_eq!(hello.connection_generation, 1);
        assert_eq!(hello.profile, TransportProfile::Default.wire() as i32);
        let installed = runtime.host_receive("host-1").unwrap();
        assert_eq!(installed.envelope_bytes, 8 * 1024 * 1024);
        assert_eq!(installed.packet_bytes, 48 * 1024);
        assert_eq!(runtime.host_receive_generation("host-1"), Some(9));

        // Reconnect on the same Host WebSocket connection: the local generation
        // advances while the Host channel advertisement keeps generation 9.
        let _second = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            true,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap();
        let hello = access
            .host
            .lock()
            .unwrap()
            .last_hello_receive
            .expect("device receive advertisement");
        assert_eq!(hello.connection_generation, 2);
        assert_eq!(runtime.host_receive_generation("host-1"), Some(9));
        assert_eq!(
            runtime.host_receive("host-1").unwrap().envelope_bytes,
            8 * 1024 * 1024
        );
    }

    #[tokio::test]
    async fn reconnect_clears_a_stale_channel_receive_advertisement() {
        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        let budget = crate::access::transport::TransportBudget::default();
        access.host.lock().unwrap().channel_receive = Some(budget.advertisement(4).unwrap());
        let client = AccessClient::new(access.url(), Some("device-token".into())).unwrap();
        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        let _ = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap();
        assert_eq!(runtime.host_receive_generation("host-1"), Some(4));

        // The replacement channel advertises nothing. The prior channel's
        // receive budget and generation must not carry over to it.
        access.host.lock().unwrap().omit_channel_receive = true;
        let error = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            true,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, CoreError::ProtocolIncompatible));
        assert!(runtime.host_receive("host-1").is_none());
        assert!(runtime.host_receive_generation("host-1").is_none());
    }

    #[tokio::test]
    async fn local_overrides_are_advertised_with_the_base_profile() {
        use crate::access::transport::{
            TransportBudget, TransportOverrides, TransportProfile, TransportSettings,
        };

        let settings = TransportSettings {
            profile: TransportProfile::Default,
            overrides: Some(TransportOverrides {
                packet_bytes: Some(48 * 1024),
                envelope_bytes: Some(8 * 1024 * 1024),
                bulk_concurrency: Some(3),
                reserved_bytes: Some(8 * 1024 * 1024),
                transfer_timeout_ms: Some(60_000),
                ..Default::default()
            }),
        };
        let local = TransportBudget::resolve(&settings).unwrap();

        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        let client = AccessClient::new(access.url(), Some("device-token".into()))
            .unwrap()
            .with_transport_budget(local);
        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        runtime.set_transport_budget(local);
        let _ = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap();

        let hello = access
            .host
            .lock()
            .unwrap()
            .last_hello_receive
            .expect("device receive advertisement");
        assert_eq!(hello.profile, TransportProfile::Default.wire() as i32);
        assert_eq!(hello.budget, Some(local.wire_budget()));
        assert_eq!(
            hello.budget.as_ref().unwrap().envelope_bytes,
            8 * 1024 * 1024
        );
    }

    #[tokio::test]
    async fn a_missing_or_invalid_host_receive_advertisement_fails_the_handshake() {
        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        access.host.lock().unwrap().omit_channel_receive = true;
        let client = AccessClient::new(access.url(), Some("device-token".into())).unwrap();
        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        let error = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, CoreError::ProtocolIncompatible));
        assert!(runtime.host_receive("host-1").is_none());

        let access = FakeAccess::start().await;
        let mut invalid = crate::access::transport::TransportBudget::default()
            .advertisement(1)
            .unwrap();
        // A positive packet increment is a relation-valid override; lowering
        // the reserved bytes below one envelope remains invalid.
        invalid.budget.as_mut().unwrap().reserved_bytes = 1024;
        access.host.lock().unwrap().channel_receive = Some(invalid);
        let client = AccessClient::new(access.url(), Some("device-token".into())).unwrap();
        let error = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, CoreError::ProtocolIncompatible));
    }

    #[tokio::test]
    async fn a_channel_that_omits_a_capability_rejects_the_operation_before_submission() {
        use crate::pairing::default_capabilities;
        use whalerein_proto::{request_payload::Payload, Capability, ListSessions, WatchSession};

        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        let mut advertised = default_capabilities();
        advertised
            .capabilities
            .retain(|value| *value != Capability::Events as i32);
        access.host.lock().unwrap().channel_capabilities = Some(advertised);

        let client = AccessClient::new(access.url(), Some("device-token".into())).unwrap();
        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        let _channel = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap();
        let negotiated = runtime.capabilities("host-1").expect("negotiated set");
        assert!(!whalerein_proto::has_capability(
            &negotiated,
            Capability::Events
        ));

        // The omitted capability is refused with the stable unsupported code
        // before any request is submitted.
        let watch = RequestPayload {
            payload: Some(Payload::WatchSession(WatchSession {
                session_id: "session-1".into(),
                interests: Some(whalerein_proto::ObservationInterests {
                    conversation: true,
                    questions: false,
                }),
            })),
        };
        let traced = access.host.lock().unwrap().request_traces.len();
        let error = require_payload_capability(&runtime, "host-1", &watch, &Diagnostics::default())
            .unwrap_err();
        assert!(matches!(error, CoreError::Unsupported));
        assert_eq!(error.code(), "unsupported_capability");
        assert_eq!(error.exit_code(), 9);
        assert_eq!(
            access.host.lock().unwrap().request_traces.len(),
            traced,
            "a missing capability must be rejected before submitting"
        );

        // An advertised capability on the same channel is still accepted.
        let list = RequestPayload {
            payload: Some(Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        };
        assert!(
            require_payload_capability(&runtime, "host-1", &list, &Diagnostics::default()).is_ok()
        );
    }

    #[tokio::test]
    async fn a_normal_channel_advertises_every_gated_capability_and_still_works() {
        use crate::cache::Cache;
        use crate::commands::CommandService;
        use std::sync::Arc;
        use whalerein_proto::{
            request_payload::Payload, Capability, Interrupt, ListApprovals, ListSessions,
            ReadWaitState, SendMessage, WatchSession,
        };

        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        let client = AccessClient::new(access.url(), Some("device-token".into())).unwrap();
        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        let channel = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap();
        let negotiated = runtime.capabilities("host-1").expect("negotiated set");
        for capability in [
            Capability::Sessions,
            Capability::Events,
            Capability::Messages,
            Capability::Approvals,
            Capability::Interrupt,
            Capability::Sync,
            Capability::Snapshot,
        ] {
            assert!(
                whalerein_proto::has_capability(&negotiated, capability),
                "{capability:?}"
            );
        }

        let gated = [
            RequestPayload {
                payload: Some(Payload::ListSessions(ListSessions {
                    instance_id: None,
                    ..Default::default()
                })),
            },
            RequestPayload {
                payload: Some(Payload::WatchSession(WatchSession {
                    session_id: "session-1".into(),
                    interests: Some(whalerein_proto::ObservationInterests {
                        conversation: true,
                        questions: false,
                    }),
                })),
            },
            RequestPayload {
                payload: Some(Payload::SendMessage(SendMessage {
                    session_id: "session-1".into(),
                    text: "hello".into(),
                    delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                    images: Vec::new(),
                    remote_refs: Vec::new(),
                    uploaded_files: Vec::new(),
                    inline_files: Vec::new(),
                })),
            },
            RequestPayload {
                payload: Some(Payload::ListApprovals(ListApprovals {
                    session_id: String::new(),
                })),
            },
            RequestPayload {
                payload: Some(Payload::Interrupt(Interrupt {
                    session_id: "session-1".into(),
                })),
            },
            RequestPayload {
                payload: Some(Payload::ReadWaitState(ReadWaitState {
                    session_id: "session-1".into(),
                })),
            },
        ];
        for payload in &gated {
            assert!(
                require_payload_capability(&runtime, "host-1", payload, &Diagnostics::default())
                    .is_ok(),
                "{:?}",
                required_capability(payload)
            );
        }
        // Discovery probes stay ungated so an older peer remains inspectable.
        let ping = RequestPayload {
            payload: Some(Payload::Ping(Default::default())),
        };
        assert!(required_capability(&ping).is_none());
        assert!(
            require_payload_capability(&runtime, "host-1", &ping, &Diagnostics::default()).is_ok()
        );

        // The same channel still carries an ordinary read.
        let cache = Arc::new(Cache::open_in_memory([3u8; 32]).unwrap());
        let service = CommandService::new(Arc::new(client), cache);
        let response = service
            .query(
                "host-1",
                "d-1",
                &channel,
                RequestPayload {
                    payload: Some(Payload::ListSessions(ListSessions {
                        instance_id: None,
                        ..Default::default()
                    })),
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            response.payload,
            Some(whalerein_proto::response_payload::Payload::SessionList(_))
        ));
    }

    #[tokio::test]
    async fn revocations_pending_handshake_rejection_stays_retryable() {
        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        access.host.lock().unwrap().handshake_rejection = Some(ErrorCode::RevocationsPending);
        let client = AccessClient::new(access.url(), Some("device-token".into())).unwrap();
        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        let error = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap_err();
        // A rejected handshake must not erase the Host's typed code: the
        // caller has to keep retrying until the Host replays revocations.
        assert!(matches!(
            &error,
            CoreError::Host {
                code: Some(ErrorCode::RevocationsPending),
                ..
            }
        ));
        assert_eq!(error.code(), "revocations_pending");
        assert_eq!(error.action(), "retry");
        assert_eq!(error.exit_code(), 8);
        assert_eq!(error.source_layer(), "host");
        assert_eq!(runtime.handshake_phase("host-1"), HandshakePhase::Failed);
        assert_eq!(
            runtime.recent_errors(),
            vec!["revocations_pending".to_owned()]
        );
    }

    #[tokio::test]
    async fn unauthorized_handshake_rejection_keeps_the_reauth_contract() {
        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        access.host.lock().unwrap().handshake_rejection = Some(ErrorCode::Forbidden);
        let client = AccessClient::new(access.url(), Some("device-token".into())).unwrap();
        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        let error = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), "forbidden");
        assert_eq!(error.action(), "reauth");
        assert_eq!(error.exit_code(), 4);
        assert!(error.device_authorization_lost());
    }

    #[tokio::test]
    async fn offline_host_marks_the_runtime_offline_and_records_the_error() {
        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        access.host.lock().unwrap().host_online = false;
        let client = AccessClient::new(access.url(), Some("device-token".into())).unwrap();
        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        let error = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, CoreError::HostOffline));
        assert_eq!(runtime.handshake_phase("host-1"), HandshakePhase::Failed);
        assert_eq!(runtime.recent_errors(), vec!["host_offline".to_owned()]);
    }

    #[tokio::test]
    async fn a_nonempty_handshake_completion_payload_is_a_protocol_version_error() {
        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        access.host.lock().unwrap().handshake_completion_body = b"unexpected".to_vec();
        let client = AccessClient::new(access.url(), Some("device-token".into())).unwrap();
        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        let error = ensure_channel(
            &runtime,
            &client,
            &identity,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, CoreError::ProtocolIncompatible),
            "{error:?}"
        );
        assert_eq!(error.code(), "protocol_version_incompatible");
        assert_eq!(error.exit_code(), 9);
        assert_eq!(error.action(), "upgrade");
        assert!(runtime.host_receive("host-1").is_none());
    }

    #[tokio::test]
    async fn bug78_ensure_channel_on_succeeds_when_started_during_connecting() {
        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        let gate = access.ws.gate_handshakes();
        let client = AccessClient::new(access.url(), Some("device-token".into())).unwrap();
        let settings = crate::access::WsSettings::parse(&access.ws_url()).unwrap();
        let connection = crate::connection::test_connection(settings, "host-1", "d-1", "token");
        assert_eq!(
            connection.generation(),
            0,
            "connection must still be in Connecting (generation 0) before ensure_channel_on"
        );

        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        let runtime_ref = &runtime;
        let access_ref = &access;
        let ensure_fut = ensure_channel_on(
            runtime_ref,
            &client,
            &identity,
            &connection,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
            None,
        );
        let release_fut = async move {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while runtime_ref.handshake_phase("host-1") != HandshakePhase::Msg1Sent
                || access_ref.ws.pending_handshakes() == 0
            {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for handshake to enter Msg1Sent while WS is gated"
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            gate.notify_waiters();
        };

        let (result, ()) = tokio::join!(ensure_fut, release_fut);
        let channel = result.expect(
            "SIGMA-I handshake started during Connecting must install on the new WS generation",
        );
        assert_eq!(connection.generation(), 1);
        assert_eq!(runtime.handshake_phase("host-1"), HandshakePhase::Complete);
        assert_eq!(
            runtime.channel("host-1").map(|c| c.channel_id().to_owned()),
            Some(channel.channel_id().to_owned())
        );
    }

    #[tokio::test]
    async fn bug78_ensure_channel_on_succeeds_when_started_during_reconnecting() {
        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        let client = AccessClient::new(access.url(), Some("device-token".into())).unwrap();
        let settings = crate::access::WsSettings::parse(&access.ws_url()).unwrap();
        let connection = crate::connection::test_connection(settings, "host-1", "d-1", "token");
        connection.wait_ready(&Cancellation::new()).await.unwrap();
        assert_eq!(connection.generation(), 1);

        // Gate the next WS upgrade and force a reconnect from gen 1 -> Reconnecting.
        let gate = access.ws.gate_handshakes();
        connection.recycle_for_test(1);
        assert_eq!(
            connection.snapshot().state,
            crate::runtime::ConnectionState::Reconnecting
        );
        assert_eq!(connection.generation(), 1);

        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        let runtime_ref = &runtime;
        let access_ref = &access;
        let ensure_fut = ensure_channel_on(
            runtime_ref,
            &client,
            &identity,
            &connection,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
            None,
        );
        let release_fut = async move {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while runtime_ref.handshake_phase("host-1") != HandshakePhase::Msg1Sent
                || access_ref.ws.pending_handshakes() == 0
            {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for handshake to enter Msg1Sent while WS reconnect is gated"
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            gate.notify_waiters();
        };

        let (result, ()) = tokio::join!(ensure_fut, release_fut);
        let channel = result.expect(
            "SIGMA-I handshake started during Reconnecting must install on the replacement WS generation",
        );
        assert_eq!(connection.generation(), 2);
        assert_eq!(runtime.handshake_phase("host-1"), HandshakePhase::Complete);
        assert_eq!(
            runtime.channel("host-1").map(|c| c.channel_id().to_owned()),
            Some(channel.channel_id().to_owned())
        );
    }

    #[tokio::test]
    async fn bug78_ensure_channel_on_rejects_replacement_between_msg1_and_msg3() {
        let access = FakeAccess::start().await;
        let (pin, grant_id) = fixture_authority(&access);
        let client = AccessClient::new(access.url(), Some("device-token".into())).unwrap();
        let settings = crate::access::WsSettings::parse(&access.ws_url()).unwrap();
        let connection = crate::connection::test_connection(settings, "host-1", "d-1", "token");
        connection.wait_ready(&Cancellation::new()).await.unwrap();
        assert_eq!(connection.generation(), 1);

        // Close the gen-1 WS immediately after delivering Msg 2 so the client
        // reconnects to gen 2 before/during Msg 3.
        access.host.lock().unwrap().close_ws_after_next_handshake = true;

        let identity = StaticIdentity::generate();
        let runtime = Runtime::new();
        let error = ensure_channel_on(
            &runtime,
            &client,
            &identity,
            &connection,
            "host-1",
            "d-1",
            false,
            Some(&pin),
            Some(&grant_id),
            None,
        )
        .await
        .expect_err("a WS replacement between Msg 1 and Msg 3 must refuse installation");
        assert!(
            matches!(error, CoreError::Unavailable(_)),
            "expected Unavailable on mid-handshake WS replacement, got {error:?}"
        );
        assert_eq!(runtime.handshake_phase("host-1"), HandshakePhase::Failed);
        assert!(
            runtime.channel("host-1").is_none(),
            "rejected handshake must not install a channel"
        );
    }
}
