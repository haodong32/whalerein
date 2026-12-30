package com.whalerein.android.state.conversation

import com.whalerein.android.state.core.SessionRef
import kotlinx.coroutines.flow.StateFlow

/**
 * Screen contract for a snapshot-driven conversation.
 *
 * `:core-bridge` implements it over the shared Rust controller; `:app` depends
 * only on this interface and `ConversationUiState`, never on generated UniFFI
 * types. Methods map one-to-one to `AppAction` values in Rust.
 */
interface ConversationController {
    val state: StateFlow<ConversationUiState>

    fun open(session: SessionRef)
    /** Release the active watch without disposing the screen. */
    fun detach()
    /** Dispose the screen. */
    fun close()
    fun updateDraft(text: String)
    fun selectDeliveryMode(mode: DeliveryMode)
    fun selectFollowMode(mode: FollowMode)
    fun submit()
    fun stop()
    fun loadOlder()
    fun loadCached()
    fun recoverSend()
    fun retryContentRead()
    fun waitForQuiescence()
    fun cancelWait()
    fun consumeAnnouncement()
    fun loadExact(messageId: String)

    /**
     * Idempotently ask Core to keep one attachment in its own cache.
     *
     * [manual] marks an explicit user tap; Core owns the tier budget, queueing
     * and dedupe, so the shell never decides whether a fetch starts.
     */
    fun ensureAttachmentCached(attachment: RenderedAttachment, manual: Boolean)

    /** Cancel one in-flight attachment download by its occurrence reference. */
    fun cancelAttachmentDownload(attachment: RenderedAttachment)

    /** Drop a queued automatic prefetch after the image left the viewport. */
    fun cancelQueuedAutoAttachment(attachment: RenderedAttachment)
}
