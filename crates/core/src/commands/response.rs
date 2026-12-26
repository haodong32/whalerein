//! Decode command replies and verify the returned receipts.

use super::*;

pub(super) fn check_result_bound(state: &RequestState, result_max_bytes: u64) -> CoreResult<()> {
    if state.result_body.len() as u64 > result_max_bytes {
        return Err(CoreError::Api {
            code: Some(ErrorCode::PayloadTooLarge),
            message: "logical result exceeds transport budget".into(),
        });
    }
    Ok(())
}

pub(super) fn decrypt_response(
    channel: &SecureChannel,
    aad: &RequestAad<'_>,
    state: &RequestState,
) -> CoreResult<ResponsePayload> {
    let payload = decrypt_response_raw(channel, aad, state)?;
    if payload.error_code != 0 {
        return Err(response_error(&payload));
    }
    Ok(payload)
}

pub(super) fn decrypt_response_raw(
    channel: &SecureChannel,
    aad: &RequestAad<'_>,
    state: &RequestState,
) -> CoreResult<ResponsePayload> {
    if state.result_body.is_empty() {
        return Err(CoreError::UnknownResult);
    }
    let frame = decode_frame(&state.result_body)?;
    let plaintext = channel.open_request(aad, &frame)?;
    let payload = ResponsePayload::decode(plaintext.as_slice())
        .map_err(|_| CoreError::Internal("invalid response payload".into()))?;
    Ok(payload)
}

/// A successful `CommandResult` with no payload is a protocol violation, with
/// the shared actionable `invalid_argument` text.
pub(super) fn response_error(payload: &ResponsePayload) -> CoreError {
    let code = match ErrorCode::try_from(payload.error_code) {
        Ok(code) => Some(code),
        // WIRE: an enum value this build does not know is a version problem,
        // never an internal retry. A malformed negative result must not be
        // reported as `internal` just because its error code is newer.
        Err(_) => return CoreError::ProtocolIncompatible,
    };
    let mut message = payload.error_detail.replace(['\n', '\r'], " ");
    crate::util::truncate_utf8(&mut message, 200);
    CoreError::Host {
        code,
        message: if message.is_empty() {
            "host rejected the request".into()
        } else {
            message
        },
    }
}

pub(super) fn source_response_error(payload: &ResponsePayload) -> CoreError {
    match response_error(payload) {
        CoreError::Host { code, message } => CoreError::Source { code, message },
        other => other,
    }
}

pub(super) fn delivery_id_of(payload: &ResponsePayload) -> Option<String> {
    match &payload.payload {
        Some(whalerein_proto::response_payload::Payload::CommandAccepted(accepted))
            if !accepted.delivery_id.is_empty() =>
        {
            Some(accepted.delivery_id.clone())
        }
        _ => None,
    }
}

pub(super) fn lifecycle_receipt_matches(
    receipt: Option<&LifecycleReceipt>,
    kind: &str,
    parent: &str,
) -> bool {
    receipt.is_some_and(|receipt| {
        if receipt.operation != kind {
            return false;
        }
        if kind != "fork" {
            return true;
        }
        if parent.is_empty() {
            return false;
        }
        if receipt.parent_session_id.as_deref() == Some(parent) {
            return true;
        }
        // FAILED/UNKNOWN fork receipts have no claimed child identity. The
        // requested parent is carried only as the reconcile key.
        matches!(receipt.disposition.as_str(), "FAILED" | "UNKNOWN")
            && receipt.reconcile_key.as_deref() == Some(parent)
    })
}

pub(super) fn lifecycle_receipt_of(
    payload: &ResponsePayload,
) -> CoreResult<Option<LifecycleReceipt>> {
    let Some(whalerein_proto::response_payload::Payload::LifecycleReceipt(receipt)) =
        &payload.payload
    else {
        return Ok(None);
    };
    let disposition = match whalerein_proto::LifecycleDisposition::try_from(receipt.disposition) {
        Ok(whalerein_proto::LifecycleDisposition::Ready) if receipt.warning_code.is_empty() => {
            "READY"
        }
        Ok(whalerein_proto::LifecycleDisposition::ReadyWithWarning)
            if receipt.warning_code == "workspace_attach_failed" =>
        {
            "READY_WITH_WARNING"
        }
        Ok(whalerein_proto::LifecycleDisposition::Failed) => "FAILED",
        Ok(whalerein_proto::LifecycleDisposition::Unknown) => "UNKNOWN",
        // A known disposition in an invalid combination is an ambiguous
        // receipt and stays recoverable. An unknown wire value is a newer
        // peer and must surface the upgrade contract instead of `unknown`.
        Ok(_) => return Err(CoreError::UnknownResult),
        Err(_) => return Err(CoreError::ProtocolIncompatible),
    };
    if !matches!(receipt.operation.as_str(), "create" | "fork") {
        return Err(CoreError::UnknownResult);
    }
    let has_identity = !receipt.session_id.trim().is_empty();
    match disposition {
        "READY" | "READY_WITH_WARNING" if !has_identity => return Err(CoreError::UnknownResult),
        "FAILED" | "UNKNOWN" if has_identity => return Err(CoreError::UnknownResult),
        _ => {}
    }
    if has_identity
        && (receipt.operation == "fork"
            && (receipt.parent_session_id.trim().is_empty()
                || receipt.parent_session_id == receipt.session_id))
    {
        return Err(CoreError::UnknownResult);
    }
    if has_identity && receipt.operation == "create" && !receipt.parent_session_id.is_empty() {
        return Err(CoreError::UnknownResult);
    }
    if disposition == "UNKNOWN"
        && !matches!(
            receipt.reconcile_mode.as_str(),
            "OPERATION_ID" | "PREFERRED_SESSION_ID" | "PARENT_SESSION_ID" | "MANUAL"
        )
    {
        return Err(CoreError::UnknownResult);
    }
    Ok(Some(LifecycleReceipt {
        session_id: receipt.session_id.clone(),
        parent_session_id: (!receipt.parent_session_id.is_empty())
            .then(|| receipt.parent_session_id.clone()),
        operation: receipt.operation.clone(),
        disposition: disposition.into(),
        warning_code: (!receipt.warning_code.is_empty()).then(|| receipt.warning_code.clone()),
        operation_id: (!receipt.operation_id.is_empty()).then(|| receipt.operation_id.clone()),
        phase: (!receipt.phase.is_empty()).then(|| receipt.phase.clone()),
        reason_code: (!receipt.reason_code.is_empty()).then(|| receipt.reason_code.clone()),
        retryable: receipt.retryable,
        reconcile_mode: (!receipt.reconcile_mode.is_empty())
            .then(|| receipt.reconcile_mode.clone()),
        reconcile_key: (!receipt.reconcile_key.is_empty()).then(|| receipt.reconcile_key.clone()),
        warning_detail: receipt
            .warning_detail
            .clone()
            .filter(|value| !value.is_empty()),
        session: receipt
            .session
            .clone()
            .map(|summary| Box::new(summary.into())),
    }))
}

pub(super) fn message_id_of(payload: &ResponsePayload) -> Option<String> {
    match &payload.payload {
        Some(whalerein_proto::response_payload::Payload::CommandAccepted(CommandAccepted {
            message_id,
            ..
        })) => Some(message_id.clone()),
        _ => None,
    }
}

pub(super) fn question_receipt_of(
    payload: &ResponsePayload,
) -> CoreResult<Option<QuestionReceiptInfo>> {
    let Some(whalerein_proto::response_payload::Payload::QuestionReceipt(receipt)) =
        &payload.payload
    else {
        return Ok(None);
    };
    let phase = match whalerein_proto::QuestionPhase::try_from(receipt.phase) {
        Ok(phase) => phase,
        // An unknown phase cannot be rendered as a receipt; fail with the
        // upgrade contract instead of silently dropping the receipt and
        // reporting a retryable unknown result at the answer boundary.
        Err(_) => return Err(CoreError::ProtocolIncompatible),
    };
    if !matches!(
        phase,
        whalerein_proto::QuestionPhase::QuestionSettled
            | whalerein_proto::QuestionPhase::QuestionReplyQueued
    ) || receipt.batch_id.is_empty()
    {
        return Ok(None);
    }
    Ok(Some(QuestionReceiptInfo {
        batch_id: receipt.batch_id.clone(),
        phase: phase.as_str_name().to_owned(),
    }))
}

/// Decode one Host result status without folding an unknown wire value into
/// `Unknown`. The zero value is the known `UNSPECIFIED` placeholder and keeps
/// the existing retryable unknown-result path; a value this build does not
/// know is a protocol mismatch per WIRE and must never look like an
/// unconfirmed (retryable) outcome.
pub(super) fn command_status(value: i32) -> CoreResult<DomainStatus> {
    match whalerein_proto::OnlineStatus::try_from(value) {
        Ok(whalerein_proto::OnlineStatus::Unspecified) => Ok(DomainStatus::Unknown),
        Ok(_) => DomainStatus::from_proto(value).ok_or(CoreError::ProtocolIncompatible),
        Err(_) => Err(CoreError::ProtocolIncompatible),
    }
}

/// Decode the optional Host error code. Zero means no code; a non-zero value
/// this build does not know is a version problem, not an internal failure.
pub(super) fn error_code_of(state: &RequestState) -> CoreResult<Option<ErrorCode>> {
    match ErrorCode::try_from(state.error_code) {
        Ok(ErrorCode::Unspecified) => Ok(None),
        Ok(code) => Ok(Some(code)),
        Err(_) => Err(CoreError::ProtocolIncompatible),
    }
}

/// A proven state is a terminal outcome or, for control commands, an explicit
/// host acceptance. `received`/`unknown` are never proof of execution.
pub(super) fn state_is_proven(state: &RequestState, allow_host_accepted: bool) -> CoreResult<bool> {
    let status = command_status(state.status)?;
    Ok(status.is_terminal() || (allow_host_accepted && status == DomainStatus::HostAccepted))
}

pub(super) fn status_error(status: DomainStatus, code: Option<ErrorCode>) -> CoreError {
    if let Some(code) = code {
        return CoreError::Host {
            code: Some(code),
            message: status.as_str().into(),
        };
    }
    match status {
        DomainStatus::HostOffline => CoreError::HostOffline,
        DomainStatus::Rejected => CoreError::HostRejected,
        DomainStatus::Unknown => CoreError::UnknownResult,
        DomainStatus::Failed => CoreError::Host {
            code: None,
            message: "command failed".into(),
        },
        _ => CoreError::Internal(format!("unexpected terminal status {}", status.as_str())),
    }
}

pub(super) fn model_selection_of(
    payload: &ResponsePayload,
) -> Option<crate::api::ModelSelectionReceipt> {
    match &payload.payload {
        Some(whalerein_proto::response_payload::Payload::ModelSelectionReceipt(receipt)) => {
            Some(receipt.clone().into())
        }
        _ => None,
    }
}
