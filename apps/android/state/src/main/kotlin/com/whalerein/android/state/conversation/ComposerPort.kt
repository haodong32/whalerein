package com.whalerein.android.state.conversation

import com.whalerein.android.state.core.SendId

/**
 * Composer delivery contract shared with the app-state bridge.
 *
 * The send id is created by the screen model *before* submission, so a retry or
 * recovery always uses the original scoped operation identity and the Host never
 * receives a duplicate send.
 */
enum class DeliveryMode {
    /** Ordinary send using the native queue where the Source supports it. */
    Queue,

    /** Explicitly ask the Host to start the run when it is currently idle. */
    StartIfIdle,

    /** Queue the draft while a run is active. */
    Steer,

    /** Explicit interruption-free immediate delivery where advertised. */
    Send,
}

enum class FollowMode {
    /** Report the submission receipt only. */
    ReceiptOnly,

    /** Follow the matching reply within a bounded deadline. */
    FollowReply,
}

data class SendReceipt(
    val sendId: SendId,
    val attempt: AttemptRef?,
    val acceptedAtMillis: Long = 0,
)
