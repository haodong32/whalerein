package com.whalerein.android.corebridge.ports

import com.whalerein.android.corebridge.BridgeFailure
import com.whalerein.android.state.core.CoreFailure
import com.whalerein.android.state.core.Outcome
import com.whalerein.android.corebridge.AppError
import com.whalerein.android.corebridge.AppQuestionBatchView
import com.whalerein.android.corebridge.ApprovalItem
import com.whalerein.android.corebridge.ErrorCode
import com.whalerein.android.corebridge.FfiException
import com.whalerein.android.corebridge.QueueItemView
import com.whalerein.android.corebridge.SessionRef as AppSessionRef
import com.whalerein.android.state.conversation.Guard
import com.whalerein.android.state.core.SessionRef

/** Stable, redacted failure for any unexpected bridge throwable. */
internal fun Throwable.toCoreFailure(): CoreFailure = when (this) {
    is BridgeFailure -> CoreFailure(code, failureMessage(code), retryable)
    is FfiException.App -> v1.toCoreFailure()
    else -> CoreFailure("internal", "The operation could not be completed.", retryable = true)
}

/** Fixed explanation for one adapter failure code; never the thrown text. */
private fun failureMessage(code: String): String = when (code) {
    "invalid_input" -> "The request was invalid."
    "not_paired" -> "The profile is not paired."
    "not_found" -> "The requested value was not found."
    "revoked" -> "The authorization was revoked."
    "host_offline" -> "The Host is offline."
    "quota_exhausted" ->
        "The traffic allowance for this workspace is used up. Access returns after the current cycle resets."
    "unavailable" -> "The service is unavailable."
    "conflict" -> "The state changed; refresh and retry."
    "timeout" -> "The operation timed out."
    "cancelled" -> "The operation was cancelled."
    "stale_history" -> "The history continuation expired."
    "security" -> "The operation was blocked for security."
    "protocol_incompatible" -> "The Host protocol is incompatible."
    "capability_missing" -> "The Host lacks a required capability."
    else -> "The operation could not be completed."
}

/** Classification for a projection failure that arrived inside a snapshot. */
internal fun AppError.toCoreFailure(): CoreFailure =
    CoreFailure(code.failureCode(), code.failureMessage(), retryable)

/**
 * Stable failure for an AppError carried by a snapshot or expected result:
 * lowercase wire code, no message, preserving retryability.
 */
internal fun AppError.toStableCoreFailure(): CoreFailure =
    CoreFailure(code.name.lowercase(), "", retryable = retryable)

internal fun SessionRef.toAppSessionRef(
    sessionId: String = this.sessionId.value,
): AppSessionRef = AppSessionRef(host.hostId.value, sessionId)

internal fun ApprovalItem.toGuard(): Guard = Guard("$approvalId:$version")

internal fun AppQuestionBatchView.toGuard(): Guard =
    Guard(guardToken.ifEmpty { "$batchId:$phase" })

internal fun QueueItemView.toGuard(): Guard = Guard(deliveryId ?: itemId)

/**
 * `:state` vocabulary for one projection code. The two capability prompts keep
 * their dedicated names; every other code reuses the shared wire spelling.
 */
private fun ErrorCode.failureCode(): String = when (this) {
    ErrorCode.UNSUPPORTED -> "capability_missing"
    ErrorCode.PROTOCOL_INCOMPATIBLE -> "protocol_incompatible"
    else -> wireName()
}

private fun ErrorCode.failureMessage(): String = when (this) {
    ErrorCode.INVALID_INPUT -> "The request was invalid."
    ErrorCode.NOT_FOUND -> "The requested value was not found."
    ErrorCode.NOT_PAIRED -> "The profile is not paired."
    ErrorCode.REVOKED -> "The authorization was revoked."
    ErrorCode.HOST_OFFLINE -> "The Host is offline."
    ErrorCode.QUOTA_EXHAUSTED ->
        "The traffic allowance for this workspace is used up. Access returns after the current cycle resets."
    ErrorCode.DEVICE_QUOTA_EXCEEDED ->
        "Device limit reached for this workspace. Remove an unused device and try again."
    ErrorCode.TIMEOUT, ErrorCode.UNKNOWN_RESULT -> "The operation timed out."
    ErrorCode.CANCELLED -> "The operation was cancelled."
    ErrorCode.UNSUPPORTED -> "The Host lacks a required capability."
    ErrorCode.PROTOCOL_INCOMPATIBLE -> "The Host protocol is incompatible."
    ErrorCode.CONFLICT, ErrorCode.STALE_CATALOG -> "The state changed; refresh and retry."
    ErrorCode.UNAVAILABLE,
    ErrorCode.UNAUTHORIZED,
    ErrorCode.AUTHENTICATION_REQUIRED,
    ErrorCode.AUTHORIZATION_EXPIRED,
    -> "The service is unavailable."
    else -> "The operation could not be completed."
}

internal inline fun <T> outcomeOf(block: () -> T): Outcome<T> = try {
    Outcome.Success(block())
} catch (cancelled: kotlinx.coroutines.CancellationException) {
    throw cancelled
} catch (error: Throwable) {
    Outcome.Failure(error.asCoreFailure())
}

internal suspend inline fun <T> suspendOutcome(crossinline block: suspend () -> T): Outcome<T> = try {
    Outcome.Success(kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) { block() })
} catch (cancelled: kotlinx.coroutines.CancellationException) {
    throw cancelled
} catch (error: Throwable) {
    Outcome.Failure(error.asCoreFailure())
}

internal inline fun <T> unconfirmedOf(block: () -> T): Outcome<T> = try {
    Outcome.Success(block())
} catch (cancelled: kotlinx.coroutines.CancellationException) {
    throw cancelled
} catch (error: Throwable) {
    val failure = error.toCoreFailure()
    if (failure.retryable) Outcome.Unconfirmed(failure) else Outcome.Failure(failure)
}

internal suspend inline fun <T> suspendUnconfirmedOf(
    crossinline block: suspend () -> T,
): Outcome<T> = try {
    Outcome.Success(kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) { block() })
} catch (cancelled: kotlinx.coroutines.CancellationException) {
    throw cancelled
} catch (error: Throwable) {
    val failure = error.toCoreFailure()
    if (failure.retryable) Outcome.Unconfirmed(failure) else Outcome.Failure(failure)
}

/** Stable lowercase wire name for one projected failure classification. */
internal fun ErrorCode.wireName(): String = when (this) {
    ErrorCode.INVALID_INPUT -> "invalid_input"
    ErrorCode.NOT_FOUND -> "not_found"
    ErrorCode.UNAUTHORIZED -> "unauthorized"
    ErrorCode.AUTHENTICATION_REQUIRED -> "authentication_required"
    ErrorCode.AUTHORIZATION_EXPIRED -> "authorization_expired"
    ErrorCode.REVOKED -> "revoked"
    ErrorCode.QUOTA_EXHAUSTED -> "quota_exhausted"
    ErrorCode.DEVICE_QUOTA_EXCEEDED -> "device_quota_exceeded"
    ErrorCode.REMOVAL_REVIEW_REQUIRED -> "removal_review_required"
    ErrorCode.HOST_OFFLINE -> "host_offline"
    ErrorCode.HOST_REJECTED -> "rejected"
    ErrorCode.TIMEOUT -> "timeout"
    ErrorCode.UNKNOWN_RESULT -> "unknown"
    ErrorCode.CONFLICT -> "conflict"
    ErrorCode.UNSUPPORTED -> "unsupported_capability"
    ErrorCode.PROTOCOL_INCOMPATIBLE -> "protocol_version_incompatible"
    ErrorCode.SELECTION_REQUIRED -> "selection_required"
    ErrorCode.INSTANCE_UNAVAILABLE -> "instance_unavailable"
    ErrorCode.APPROVAL_DIGEST_MISMATCH -> "payload_digest_mismatch"
    ErrorCode.CANCELLED -> "cancelled"
    ErrorCode.NOT_PAIRED -> "not_paired"
    ErrorCode.CHANNEL_MISMATCH -> "channel_mismatch"
    ErrorCode.PAYLOAD_TOO_LARGE -> "payload_too_large"
    ErrorCode.RATE_LIMITED -> "rate_limited"
    ErrorCode.UNAVAILABLE -> "unavailable"
    ErrorCode.INTERNAL -> "internal_error"
    ErrorCode.STALE_CATALOG -> "stale_catalog"
    ErrorCode.NOT_OPEN -> "not_open"
    ErrorCode.UNKNOWN_SCENARIO -> "unknown_scenario"
    ErrorCode.TLS_UNTRUSTED -> "tls_untrusted"
    ErrorCode.LOCAL_NETWORK_DENIED -> "local_network_denied"
    ErrorCode.SERVER_MISMATCH -> "server_mismatch"
    ErrorCode.INVITATION_EXPIRED -> "invitation_expired"
    ErrorCode.INVITATION_INVALID -> "invitation_invalid"
    ErrorCode.INSECURE_DOWNGRADE -> "insecure_downgrade"
    ErrorCode.OTHER -> "other"
}
