package com.whalerein.android.state.conversation

import com.whalerein.android.state.core.CoreFailure
import com.whalerein.android.state.core.Outcome
import com.whalerein.android.state.core.SendId
import com.whalerein.android.state.core.SessionRef

/**
 * Legacy composer submission contract.
 *
 * Only the delivery/follow modes and the receipt are consumed by production; the
 * request and result types plus [ComposerPort] are used by the legacy Kotlin
 * screen model and the debug gallery, so they live in test fixtures.
 */

data class SendRequest(
    val scope: SessionRef,
    val sendId: SendId,
    val text: String,
    val mode: DeliveryMode,
    val follow: FollowMode,
)

data class ReplyRequest(
    val scope: SessionRef,
    val sendId: SendId,
    val attempt: AttemptRef?,
    val timeoutMillis: Long,
)

/** Typed follow result. A confirmed reply can still have unreadable content. */
sealed interface ReplyResult {
    data class Reply(val message: Message) : ReplyResult

    /** The follow reached pending Host input rather than a final reply. */
    data class PendingInput(val item: PendingItem) : ReplyResult

    /** The reply is confirmed but its content cannot be read right now. */
    data class ConfirmedUnread(val failure: CoreFailure) : ReplyResult

    data object TimedOut : ReplyResult

    data class Failed(val failure: CoreFailure) : ReplyResult
}

data class RecoveryRequest(
    val scope: SessionRef,
    val sendId: SendId,
)

/** Recovery by original operation identity; never resubmits. */
sealed interface RecoveryResult {
    data class Confirmed(val receipt: SendReceipt, val reply: Message? = null) : RecoveryResult

    data class ConfirmedUnread(
        val receipt: SendReceipt,
        val failure: CoreFailure,
    ) : RecoveryResult

    data class StillUnconfirmed(val failure: CoreFailure) : RecoveryResult

    data class Failed(val failure: CoreFailure) : RecoveryResult
}

interface ComposerPort {
    suspend fun submit(request: SendRequest): Outcome<SendReceipt>

    suspend fun readReply(request: ReplyRequest): ReplyResult

    suspend fun recover(request: RecoveryRequest): RecoveryResult
}
