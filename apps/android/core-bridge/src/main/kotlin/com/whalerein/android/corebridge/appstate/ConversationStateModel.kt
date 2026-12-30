// Snapshot-driven conversation state for the Android thin shell.
//
// The class renders `ConversationSnapshot` values into the existing
// `ConversationUiState`, so Compose screens stay unchanged while every business
// decision (delivery, history merge, approvals, queue, command lifecycle) stays
// in Core's `app_state` module.

package com.whalerein.android.corebridge.appstate

import com.whalerein.android.state.attachments.AttachmentCaching
import com.whalerein.android.state.attachments.AttachmentScope
import com.whalerein.android.state.attachments.CachedAttachment
import com.whalerein.android.state.conversation.AttemptRef
import com.whalerein.android.state.conversation.CommittedMessageItem
import com.whalerein.android.state.conversation.ConversationItem
import com.whalerein.android.state.conversation.ConversationStatus
import com.whalerein.android.state.conversation.ConversationUiState
import com.whalerein.android.state.conversation.ComposerAvailability
import com.whalerein.android.state.conversation.ComposerUiState
import com.whalerein.android.state.conversation.ConversationController
import com.whalerein.android.state.conversation.DeliveryMode
import com.whalerein.android.state.conversation.DraftPort
import com.whalerein.android.state.conversation.DraftStore
import com.whalerein.android.state.conversation.FollowMode
import com.whalerein.android.state.conversation.HistoryPagerStatus
import com.whalerein.android.state.conversation.HistoryUiState
import com.whalerein.android.state.conversation.Message
import com.whalerein.android.state.conversation.MessageBlock
import com.whalerein.android.state.conversation.MessageBlockKind
import com.whalerein.android.state.conversation.MessageRole
import com.whalerein.android.state.conversation.PendingEntryUiState
import com.whalerein.android.state.conversation.PendingItem
import com.whalerein.android.state.conversation.PendingQueueItem
import com.whalerein.android.state.conversation.PendingApproval
import com.whalerein.android.state.conversation.PreviewBlock
import com.whalerein.android.state.conversation.RenderedAttachment
import com.whalerein.android.state.conversation.Question
import com.whalerein.android.state.conversation.QuestionBatch
import com.whalerein.android.state.conversation.QuestionKind
import com.whalerein.android.state.conversation.QuestionOption
import com.whalerein.android.state.conversation.RunPhase
import com.whalerein.android.state.conversation.SendReceipt
import com.whalerein.android.state.conversation.SendUiState
import com.whalerein.android.state.conversation.StopUiState
import com.whalerein.android.state.conversation.StreamingPreviewItem
import com.whalerein.android.state.conversation.ToolActivity
import com.whalerein.android.state.conversation.ToolActivityItem
import com.whalerein.android.state.conversation.ToolActivityState
import com.whalerein.android.state.conversation.WaitUiState
import com.whalerein.android.state.conversation.WatchEndReason
import com.whalerein.android.state.conversation.WatchUiState
import com.whalerein.android.state.core.AttemptId
import com.whalerein.android.state.core.CoreFailure
import com.whalerein.android.state.core.SendId
import com.whalerein.android.state.core.SessionRef
import com.whalerein.android.corebridge.ports.toAppSessionRef
import com.whalerein.android.corebridge.ports.toCoreFailure
import com.whalerein.android.corebridge.ports.toCachedAttachment
import com.whalerein.android.corebridge.ports.toGuard
import com.whalerein.android.corebridge.ports.toStableCoreFailure
import androidx.lifecycle.ViewModel
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.launch
import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.AttachmentTransfer
import com.whalerein.android.corebridge.AttachmentsSnapshot
import com.whalerein.android.corebridge.AppCommandStatus
import com.whalerein.android.corebridge.AppDeliveryChoice
import com.whalerein.android.corebridge.AppQuestionBatchView
import com.whalerein.android.corebridge.AppQuestionFreshness
import com.whalerein.android.corebridge.AppQuestionsView
import com.whalerein.android.corebridge.ApprovalItem
import com.whalerein.android.corebridge.SessionRef as AppSessionRef
import com.whalerein.android.corebridge.BlockPayload
import com.whalerein.android.corebridge.ConversationSnapshot
import com.whalerein.android.corebridge.ItemRole
import com.whalerein.android.corebridge.LiveDelta
import com.whalerein.android.corebridge.PreviewKind
import com.whalerein.android.corebridge.QueueItemAction
import com.whalerein.android.corebridge.QueueItemView
import com.whalerein.android.corebridge.TimelineItem
import com.whalerein.android.corebridge.ToolAttachment as AppToolAttachment
import com.whalerein.android.corebridge.ToolRunState
import com.whalerein.android.corebridge.WaitPhase

/**
 * Maps the Rust conversation store onto the existing Compose state.
 *
 * One instance per screen; [open] attaches a session and every other method
 * forwards an intent. Streaming text is assembled from `LiveDelta` values until
 * the committed message replaces the preview.
 */
class ConversationStateModel(
    private val controller: AppControllerBridge,
    drafts: DraftPort? = null,
    /** Core attachment-cache intents; null in adapters without Core. */
    private val attachmentCaching: AttachmentCaching? = null,
) : ViewModel(), ConversationController {
    private val _state = MutableStateFlow(ConversationUiState())
    override val state: StateFlow<ConversationUiState> = _state.asStateFlow()

    private var scoped: SessionRef? = null
    private var attached = false
    private var opened = false
    private var renderedRevision = 0uL
    private var draft: String = ""
    private var follow = FollowMode.ReceiptOnly
    private var submitting = false
    private var followRequest: FollowRequest? = null
    private val live = PreviewAccumulator()
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
    private var collection: Job? = null
    /** Core-backed draft persistence; `null` only for callers without storage. */
    private val draftStore: DraftStore? = drafts?.let(::DraftStore)
    private var draftLease: DraftStore.Lease? = null
    /** Serializes watch open/close so a background close cannot overtake a reopen. */
    private val lifecycle = Mutex()
    private var watchJob: Job? = null
    private var draftSave: Job? = null
    /** Text handed to the current send, cleared once the command settles. */
    private var submittedDraft: String? = null
    /** Send identity whose recovery is in flight, shown until the receipt lands. */
    @Volatile
    private var recovering: SendId? = null

    init {
        collection = scope.launch {
            controller.conversation.filterNotNull().collect { snapshot ->
                render(snapshot)
            }
        }
        scope.launch {
            controller.attachments.filterNotNull().collect(::publishAttachmentTransfers)
        }
        scope.launch {
            controller.live.collect { delta -> applyDelta(delta) }
        }
    }

    override fun open(session: SessionRef) {
        if (scoped == session) {
            // Foreground return: reattach the observation without resetting the
            // draft, follow choice or rendered transcript.
            if (!attached) {
                attached = true
                syncWatch(session)
            }
            return
        }
        scoped = session
        attached = true
        opened = false
        draft = ""
        draftLease = null
        submittedDraft = null
        follow = FollowMode.ReceiptOnly
        live.reset()
        _state.value = ConversationUiState(
            session = session,
            status = ConversationStatus.Loading,
        )
        controller.attachments.value?.let(::publishAttachmentTransfers)
        claimDraft(session)
        syncWatch(session)
    }

    /**
     * Applies the current [attached] intent under a lock.
     *
     * Backgrounding and foregrounding can race a dispatched close against the
     * reopen; serializing them keeps the final state equal to the last intent
     * instead of letting a stale close clear the transcript.
     */
    private fun syncWatch(session: SessionRef) {
        val gate = controller.beginConversationLifecycle(
            if (attached) session.toAppSessionRef() else null,
        )
        val previous = watchJob
        val job = scope.launch {
            previous?.join()
            lifecycle.withLock {
                if (scoped != session) return@withLock
                try {
                    if (attached) {
                        if (opened) {
                            try {
                                controller.dispatch(AppAction.ReconnectConversation)
                            } catch (cancel: kotlinx.coroutines.CancellationException) {
                                throw cancel
                            } catch (error: Throwable) {
                                // Only fall back to a full open when Core no
                                // longer holds the paused conversation (`not_open`).
                                if (error.toCoreFailure().code != "not_open") {
                                    throw error
                                }
                                controller.dispatch(
                                    AppAction.OpenConversation(session.toAppSessionRef()),
                                )
                            }
                        } else {
                            controller.dispatch(
                                AppAction.OpenConversation(session.toAppSessionRef()),
                            )
                            opened = true
                        }
                    } else {
                        // Pause keeps Core's retained conversation cursor intact
                        // so foreground return reconnects without reopening.
                        controller.dispatch(AppAction.PauseConversation)
                    }
                } catch (error: Throwable) {
                    if (scoped == session && attached) {
                        _state.value = _state.value.copy(status = ConversationStatus.Failed)
                    }
                }
                renderCurrent()
            }
        }
        job.invokeOnCompletion { controller.completeConversationLifecycle(gate) }
        watchJob = job
    }

    private fun claimDraft(session: SessionRef) {
        val store = draftStore ?: return
        scope.launch {
            when (val claimed = store.claim(session)) {
                is com.whalerein.android.state.core.Outcome.Success -> {
                    if (scoped != session) return@launch
                    draftLease = claimed.value.lease
                    if (draft.isNotEmpty()) {
                        // The user typed before the claim resolved; the newer
                        // text owns the composer and the store.
                        persistDraft()
                        return@launch
                    }
                    val loaded = claimed.value.text ?: return@launch
                    draft = loaded
                    _state.value = _state.value.copy(
                        composer = _state.value.composer.copy(text = loaded),
                    )
                }
                else -> Unit
            }
        }
    }

    override fun detach() {
        if (!attached) return
        attached = false
        clearLivePreview()
        scoped?.let(::syncWatch)
    }

    override fun close() {
        if (attached) {
            attached = false
            // The controller outlives the screen, so release the watch through
            // its own scope before this screen's collector is cancelled.
            controller.closeConversation()
        }
        releaseDraft()
        scope.cancel()
    }

    /**
     * Flushes the draft on a scope that is independent of the screen: leaving
     * the route must persist the text even though the collector is cancelled.
     */
    private fun releaseDraft() {
        val store = draftStore ?: return
        val lease = draftLease ?: return
        // A send still in flight owns the text: keep it so a rejection or an
        // unconfirmed outcome can restore the composer, and only clear it once
        // Core produced a receipt.
        val text = when (_state.value.send) {
            is SendUiState.ReceiptOnly,
            is SendUiState.FollowedReply,
            is SendUiState.FollowPending,
            is SendUiState.FollowTimedOut,
            -> ""
            else -> if (draft.isEmpty()) submittedDraft ?: draft else draft
        }
        draftLease = null
        draftSave?.cancel()
        CoroutineScope(SupervisorJob() + Dispatchers.IO).launch {
            runCatching { store.release(lease, text) }
        }
    }

    override fun onCleared() {
        close()
    }

    override fun updateDraft(text: String) {
        draft = text
        _state.value = _state.value.copy(composer = _state.value.composer.copy(text = text))
        persistDraft()
    }

    /** Debounced write so typing never blocks the composer. */
    private fun persistDraft() {
        val store = draftStore ?: return
        val lease = draftLease ?: return
        val text = draft
        val revision = store.update(lease, text)
        draftSave?.cancel()
        draftSave = scope.launch {
            delay(DRAFT_DEBOUNCE_MILLIS)
            store.setAndFlush(lease, text, revision)
        }
    }

    override fun selectDeliveryMode(mode: DeliveryMode) {
        val session = scoped ?: return
        val previous = _state.value.composer.mode
        scope.launch {
            try {
                controller.dispatchScoped(
                    session.toAppSessionRef(),
                    AppAction.SetDelivery(mode.toChoice()),
                )
            } catch (error: Throwable) {
                if (scoped == session) {
                    _state.value = _state.value.copy(
                        composer = _state.value.composer.copy(mode = previous),
                    )
                }
            }
        }
        _state.value = _state.value.copy(composer = _state.value.composer.copy(mode = mode))
    }

    override fun selectFollowMode(mode: FollowMode) {
        follow = mode
    }

    override fun submit() {
        val session = scoped ?: return
        val text = draft.trim()
        if (text.isEmpty() || submitting) return
        submitting = true
        val mode = _state.value.composer.mode
        val known = _state.value.items
            .filterIsInstance<CommittedMessageItem>()
            .map { it.message.messageId }
            .toSet()
        val followReply = follow == FollowMode.FollowReply
        submittedDraft = draft
        draft = ""
        _state.value = _state.value.copy(
            composer = _state.value.composer.copy(text = "", submitting = true),
            send = SendUiState.Submitting(SendId("pending"), session),
        )
        scope.launch {
            val sendId = SendId("send-${System.currentTimeMillis()}")
            try {
                controller.dispatchScoped(
                    session.toAppSessionRef(),
                    AppAction.SendMessage(text, mode.toChoice()),
                )
                if (followReply) {
                    followRequest = FollowRequest(
                        sendId = sendId,
                        startedAt = System.currentTimeMillis(),
                        known = known,
                    )
                }
                submitting = false
                renderCurrent()
            } catch (error: Throwable) {
                submitting = false
                if (scoped == session) {
                    draft = submittedDraft ?: text
                    submittedDraft = null
                    renderCurrent()
                    _state.value = _state.value.copy(
                        composer = _state.value.composer.copy(text = draft, submitting = false),
                        send = SendUiState.DefiniteFailure(error.toCoreFailure()),
                    )
                } else {
                    _state.value = _state.value.copy(
                        composer = _state.value.composer.copy(submitting = false),
                    )
                }
            }
        }
    }

    override fun stop() {
        val session = scoped ?: return
        scope.launch {
            try {
                controller.dispatchScoped(session.toAppSessionRef(), AppAction.Interrupt)
            } catch (error: Throwable) {
                if (scoped == session) {
                    _state.value = _state.value.copy(
                        watch = WatchUiState.Failed(error.toCoreFailure()),
                    )
                }
            }
        }
    }

    override fun loadOlder() {
        val session = scoped ?: return
        scope.launch {
            try {
                controller.dispatchScoped(session.toAppSessionRef(), AppAction.LoadOlderHistory)
                renderCurrent()
            } catch (error: Throwable) {
                if (scoped == session) {
                    projectHistoryFailure(error)
                }
            }
        }
    }

    override fun loadCached() {
        val session = scoped ?: return
        scope.launch {
            try {
                controller.dispatchScoped(session.toAppSessionRef(), AppAction.LoadCachedHistory)
                renderCurrent()
            } catch (error: Throwable) {
                if (scoped == session) {
                    projectHistoryFailure(error)
                }
            }
        }
    }

    private fun projectHistoryFailure(error: Throwable) {
        val failure = error.toCoreFailure()
        renderCurrent()
        _state.value = _state.value.copy(
            history = _state.value.history.copy(
                status = HistoryPagerStatus.Failed(failure),
                failure = failure,
            ),
        )
    }

    override fun recoverSend() {
        val session = scoped ?: return
        val sendId = when (val send = _state.value.send) {
            is SendUiState.Unconfirmed -> send.sendId
            is SendUiState.FollowTimedOut -> send.sendId
            else -> return
        }
        recovering = sendId
        _state.value = _state.value.copy(send = SendUiState.Recovering(sendId))
        scope.launch {
            try {
                controller.dispatchScoped(session.toAppSessionRef(), AppAction.RecoverSend)
                recovering = null
                renderCurrent()
                if (_state.value.send is SendUiState.Recovering) {
                    recovering = null
                    renderCurrent()
                }
            } catch (error: Throwable) {
                recovering = null
                if (scoped == session) {
                    renderCurrent()
                    _state.value = _state.value.copy(
                        send = SendUiState.DefiniteFailure(error.toCoreFailure()),
                    )
                }
            }
        }
    }

    override fun retryContentRead() {
        if (_state.value.send !is SendUiState.ConfirmedUnread) return
        val session = scoped ?: return
        scope.launch {
            try {
                controller.dispatchScoped(session.toAppSessionRef(), AppAction.RetryContentRead)
                renderCurrent()
            } catch (error: Throwable) {
                if (scoped == session) {
                    renderCurrent()
                    _state.value = _state.value.copy(
                        send = SendUiState.DefiniteFailure(error.toCoreFailure()),
                    )
                }
            }
        }
    }

    override fun waitForQuiescence() {
        val session = scoped ?: return
        scope.launch {
            try {
                controller.dispatchScoped(
                    session.toAppSessionRef(),
                    AppAction.WaitForQuiescence(timeoutMs = 120_000uL),
                )
            } catch (error: Throwable) {
                if (scoped == session) {
                    _state.value = _state.value.copy(
                        wait = WaitUiState.Failed(error.toCoreFailure()),
                    )
                }
            }
        }
    }

    override fun cancelWait() {
        val session = scoped ?: return
        scope.launch {
            try {
                controller.dispatchScoped(session.toAppSessionRef(), AppAction.CancelWait)
            } catch (error: Throwable) {
                if (scoped == session) {
                    _state.value = _state.value.copy(
                        wait = WaitUiState.Failed(error.toCoreFailure()),
                    )
                }
            }
        }
    }

    override fun consumeAnnouncement() = Unit

    override fun loadExact(messageId: String) = Unit

    private fun renderCurrent() {
        controller.conversationSnapshot()?.let(::render)
    }

    @Synchronized
    private fun render(snapshot: ConversationSnapshot) {
        val session = scoped ?: return
        if (snapshot.revision < renderedRevision) return
        renderedRevision = snapshot.revision
        if (snapshot.session?.hostId != session.host.hostId.value ||
            snapshot.session?.sessionId != session.sessionId.value
        ) {
            return
        }
        if (snapshot.watch.ended || snapshot.history.error != null) {
            live.reset()
        }
        resolveSubmittedDraft(snapshot)
        val toolAttachments = collectToolAttachments(snapshot)
        val items = buildList {
            snapshot.timeline.forEach { add(committedItem(it)) }
            live.previewItems().forEach { add(it) }
            live.toolItems().forEach { item ->
                val activity = (item as ToolActivityItem).activity
                add(
                    ToolActivityItem(
                        activity.copy(
                            attachments = toolAttachments[activity.callId].orEmpty(),
                        ),
                    ),
                )
            }
        }
        val next = ConversationUiState(
            session = session,
            status = if (snapshot.history.cached &&
                snapshot.status == com.whalerein.android.corebridge.LoadStatus.READY
            ) {
                ConversationStatus.Cached
            } else {
                snapshot.status.toStatus()
            },
            items = items,
            phase = if (snapshot.queue?.running == true) RunPhase.Running else RunPhase.Idle,
            history = history(snapshot),
            composer = ComposerUiState(
                text = draft,
                mode = snapshot.delivery.selected.toMode(),
                follow = follow,
                availability = if (snapshot.composer.canSend) {
                    ComposerAvailability.Available
                } else {
                    ComposerAvailability.Unavailable
                },
                submitting = submitting,
            ),
            send = followState(snapshot, items) ?: sendState(snapshot),
            wait = waitState(snapshot),
            stop = StopUiState.Idle,
            pendingEntry = pendingEntry(snapshot.approvals, snapshot.questions),
            pendingQueue = snapshot.queue?.items?.map(::queueItem) ?: emptyList(),
            watch = watchState(snapshot),
        )
        // The attachment store publishes on its own revision; keep the newest
        // projection instead of overwriting it with the value read above.
        _state.update { current -> next.copy(attachmentTransfers = current.attachmentTransfers) }
    }

    /**
     * Project Core's attachment transfer snapshot for the open session.
     *
     * Keys are Core's stable content identities, so one cached content key can
     * back several occurrence references without a second lookup table.
     */
    private fun publishAttachmentTransfers(snapshot: AttachmentsSnapshot) {
        val session = scoped ?: return
        val projected = projectAttachmentTransfers(session.toAppSessionRef(), snapshot.transfers)
        _state.update { current -> current.copy(attachmentTransfers = projected) }
    }

    private fun attachmentScope(
        session: SessionRef,
        attachment: RenderedAttachment,
    ): AttachmentScope = AttachmentScope(
        instanceId = session.host.instance,
        session = session,
        attachmentId = attachment.attachmentId,
        cacheKey = attachment.cacheKey,
        mediaType = attachment.mediaType,
        displayName = attachment.name.orEmpty(),
        sizeBytes = attachment.size,
    )

    override fun ensureAttachmentCached(attachment: RenderedAttachment, manual: Boolean) {
        val session = scoped ?: return
        val caching = attachmentCaching ?: return
        val target = attachmentScope(session, attachment)
        scope.launch { runCatching { caching.ensureCached(target, manual) } }
    }

    override fun cancelAttachmentDownload(attachment: RenderedAttachment) {
        val session = scoped ?: return
        scope.launch {
            runCatching {
                controller.dispatch(
                    AppAction.CancelAttachment(
                        session = session.toAppSessionRef(),
                        attachmentRef = attachment.attachmentId,
                    ),
                )
            }
        }
    }

    override fun cancelQueuedAutoAttachment(attachment: RenderedAttachment) {
        val session = scoped ?: return
        val caching = attachmentCaching ?: return
        val target = attachmentScope(session, attachment)
        scope.launch { runCatching { caching.cancelQueuedAuto(target) } }
    }

    /**
     * Clears the persisted draft once Core accepted the send; a rejected send
     * restores the text so the user can retry without retyping.
     */
    private fun resolveSubmittedDraft(snapshot: ConversationSnapshot) {
        val submitted = submittedDraft ?: return
        when (snapshot.command.status) {
            AppCommandStatus.ACCEPTED, AppCommandStatus.SETTLED -> {
                submittedDraft = null
                val store = draftStore ?: return
                val lease = draftLease ?: return
                if (draft.isNotEmpty()) return
                scope.launch { store.clearIfCurrent(lease, submitted) }
            }
            AppCommandStatus.REJECTED -> {
                submittedDraft = null
                if (draft.isEmpty()) {
                    draft = submitted
                }
            }
            else -> Unit
        }
    }

    private fun history(snapshot: ConversationSnapshot): HistoryUiState {
        val view = snapshot.history
        val error = view.error
        val status = when {
            error != null -> HistoryPagerStatus.Failed(error.toStableCoreFailure())
            view.loading -> HistoryPagerStatus.LoadingOlder
            view.cached -> HistoryPagerStatus.Cached(atEnd = view.complete)
            view.complete -> HistoryPagerStatus.Ready(atEnd = true)
            else -> HistoryPagerStatus.Ready(atEnd = false)
        }
        return HistoryUiState(
            status = status,
            cached = view.cached,
            // The window stops accepting pages once it reaches its memory
            // budget; offering "load older" would be a dead button.
            hasOlder = view.hasMore && !view.windowCapped,
            failure = error?.toStableCoreFailure(),
        )
    }

    private fun sendState(snapshot: ConversationSnapshot): SendUiState {
        val session = scoped ?: return SendUiState.Idle
        val command = snapshot.command
        val recoveringId = recovering
        if (recoveringId != null) {
            if (command.status == AppCommandStatus.UNCERTAIN) {
                return SendUiState.Recovering(recoveringId)
            }
            recovering = null
        }
        val sendId = SendId(command.requestId ?: command.commandId ?: "pending")
        val receipt = SendReceipt(sendId, attempt = null, acceptedAtMillis = 0)
        return when (command.status) {
            AppCommandStatus.IDLE ->
                if (submitting) SendUiState.Submitting(sendId, session) else SendUiState.Idle
            AppCommandStatus.SUBMITTED -> SendUiState.Submitting(sendId, session)
            AppCommandStatus.ACCEPTED -> SendUiState.ReceiptOnly(sendId, receipt)
            AppCommandStatus.SETTLED -> command.replyError?.let { error ->
                SendUiState.ConfirmedUnread(sendId, receipt, error.toStableCoreFailure())
            } ?: SendUiState.ReceiptOnly(sendId, receipt)
            AppCommandStatus.UNCERTAIN ->
                SendUiState.Unconfirmed(
                    sendId,
                    command.error?.toStableCoreFailure() ?: offlineFailure(),
                )
            AppCommandStatus.REJECTED ->
                SendUiState.DefiniteFailure(
                    command.error?.toStableCoreFailure() ?: offlineFailure(),
                )
        }
    }

    private fun waitState(snapshot: ConversationSnapshot): WaitUiState {
        val approvals = snapshot.approvals.map(::approval)
        val batches = snapshot.questions.batches.filter { it.answerable }.map(::batch)
        return when (snapshot.wait.phase) {
            WaitPhase.WAITING -> WaitUiState.Waiting(snapshot.wait.waitId ?: "wait")
            WaitPhase.QUIESCENT -> WaitUiState.Quiescent
            WaitPhase.APPROVAL_INPUT ->
                approvals.firstOrNull()?.let { WaitUiState.ApprovalInput(PendingItem.Approval(it)) }
                    ?: WaitUiState.Quiescent
            WaitPhase.QUESTION_INPUT ->
                batches.firstOrNull()?.let { WaitUiState.QuestionInput(PendingItem.Questions(it)) }
                    ?: WaitUiState.Quiescent
            WaitPhase.TIMED_OUT -> WaitUiState.TimedOut
            WaitPhase.CANCELLED -> WaitUiState.Cancelled
            WaitPhase.FAILED -> WaitUiState.Failed(offlineFailure())
            WaitPhase.IDLE -> WaitUiState.Idle
        }
    }

    /** Follow-reply is a bounded client observation over the committed timeline. */
    private fun followState(
        snapshot: ConversationSnapshot,
        items: List<ConversationItem>,
    ): SendUiState? {
        val request = followRequest ?: return null
        val reply = items.filterIsInstance<CommittedMessageItem>().lastOrNull { item ->
            item.message.messageId !in request.known &&
                item.message.role == MessageRole.Assistant
        }
        if (reply != null) {
            followRequest = null
            return SendUiState.FollowedReply(
                request.sendId,
                SendReceipt(request.sendId, attempt = null, acceptedAtMillis = request.startedAt),
                reply.message,
            )
        }
        if (snapshot.approvals.isNotEmpty() || snapshot.questions.batches.any { it.answerable }) {
            followRequest = null
            return null
        }
        if (System.currentTimeMillis() - request.startedAt > FOLLOW_TIMEOUT_MS) {
            followRequest = null
            return SendUiState.FollowTimedOut(
                request.sendId,
                SendReceipt(request.sendId, attempt = null, acceptedAtMillis = request.startedAt),
            )
        }
        return SendUiState.FollowPending(
            request.sendId,
            SendReceipt(request.sendId, attempt = null, acceptedAtMillis = request.startedAt),
        )
    }

    private fun watchState(snapshot: ConversationSnapshot): WatchUiState = when {
        snapshot.watch.ended -> WatchUiState.Ended(WatchEndReason.Requested)
        snapshot.watch.reconnecting || snapshot.watch.live -> WatchUiState.Watching
        else -> WatchUiState.Idle
    }

    private fun pendingEntry(
        approvals: List<ApprovalItem>,
        questions: AppQuestionsView,
    ): PendingEntryUiState {
        if (questions.freshness == AppQuestionFreshness.UNAVAILABLE) {
            return PendingEntryUiState.Unavailable(
                questions.error?.toStableCoreFailure() ?: offlineFailure(),
            )
        }
        if (questions.freshness == AppQuestionFreshness.STALE) {
            return PendingEntryUiState.Stale(
                questions.error?.toStableCoreFailure() ?: offlineFailure(),
            )
        }
        val items = buildList<PendingItem> {
            approvals.forEach { add(PendingItem.Approval(approval(it))) }
            questions.batches.filter { it.answerable }.forEach { add(PendingItem.Questions(batch(it))) }
        }
        return if (items.isEmpty()) PendingEntryUiState.CurrentEmpty else PendingEntryUiState.Current(items)
    }

    /** Flat field projection of one attachment block; see `MessageBlock.FIELD_*`. */
    private fun attachmentFields(payload: BlockPayload.Attachment): Map<String, String> =
        buildMap {
            put(MessageBlock.FIELD_ATTACHMENT_ID, payload.reference)
            put(MessageBlock.FIELD_ATTACHMENT_NAME, payload.name)
            put(MessageBlock.FIELD_ATTACHMENT_AVAILABLE, payload.available.toString())
            put(MessageBlock.FIELD_ATTACHMENT_MEDIA_TYPE, payload.mediaType)
            put(MessageBlock.FIELD_ATTACHMENT_SIZE, payload.size.toString())
            put(MessageBlock.FIELD_ATTACHMENT_CACHE_KEY, payload.cacheKey)
            put(MessageBlock.FIELD_ATTACHMENT_WIDTH, payload.width.toString())
            put(MessageBlock.FIELD_ATTACHMENT_HEIGHT, payload.height.toString())
            payload.localPath?.let { put(MessageBlock.FIELD_ATTACHMENT_LOCAL_PATH, it) }
        }

    /** Flat field projection of one tool result and its attachment parts. */
    private fun toolFields(payload: BlockPayload.Tool): Map<String, String> = buildMap {
        put(MessageBlock.FIELD_CALL_ID, payload.callId)
        put(MessageBlock.FIELD_TITLE, payload.name)
        if (payload.attachments.isEmpty()) return@buildMap
        put(MessageBlock.FIELD_TOOL_ATTACHMENT_COUNT, payload.attachments.size.toString())
        payload.attachments.forEachIndexed { index, attachment ->
            fun field(name: String, value: String) {
                put(MessageBlock.toolAttachmentField(index, name), value)
            }
            field(MessageBlock.FIELD_ATTACHMENT_ID, attachment.reference)
            field(MessageBlock.FIELD_ATTACHMENT_NAME, attachment.name)
            field(MessageBlock.FIELD_ATTACHMENT_AVAILABLE, attachment.available.toString())
            field(MessageBlock.FIELD_ATTACHMENT_MEDIA_TYPE, attachment.mediaType)
            field(MessageBlock.FIELD_ATTACHMENT_SIZE, attachment.size.toString())
            field(MessageBlock.FIELD_ATTACHMENT_CACHE_KEY, attachment.cacheKey)
            field(MessageBlock.FIELD_ATTACHMENT_WIDTH, attachment.width.toString())
            field(MessageBlock.FIELD_ATTACHMENT_HEIGHT, attachment.height.toString())
            attachment.localPath?.let {
                field(MessageBlock.FIELD_ATTACHMENT_LOCAL_PATH, it)
            }
        }
    }

    /** Tool-result attachment parts by canonical call id, for live tool cards. */
    private fun collectToolAttachments(
        snapshot: ConversationSnapshot,
    ): Map<String, List<RenderedAttachment>> = buildMap {
        snapshot.timeline.forEach { item ->
            item.blocks.forEach { block ->
                val payload = block.payload as? BlockPayload.Tool ?: return@forEach
                if (payload.attachments.isEmpty()) return@forEach
                put(payload.callId, payload.attachments.map { it.toRenderedAttachment() })
            }
        }
    }

    private fun committedItem(item: TimelineItem): ConversationItem = CommittedMessageItem(
        Message(
            messageId = item.itemId,
            role = item.role.toRole(),
            blocks = item.blocks.map { block ->
                val payload = block.payload
                when (payload) {
                    is BlockPayload.Text -> MessageBlock(
                        blockId = block.blockId,
                        kind = MessageBlockKind.Text,
                        text = payload.text,
                    )

                    is BlockPayload.Reasoning -> MessageBlock(
                        blockId = block.blockId,
                        kind = MessageBlockKind.Reasoning,
                        text = payload.text,
                    )

                    is BlockPayload.Tool -> MessageBlock(
                        blockId = block.blockId,
                        kind = MessageBlockKind.Tool,
                        text = payload.summary.orEmpty(),
                        fields = toolFields(payload),
                    )

                    is BlockPayload.Notice -> MessageBlock(
                        blockId = block.blockId,
                        kind = MessageBlockKind.Notice,
                        text = payload.summary.orEmpty(),
                        fields = mapOf(MessageBlock.FIELD_NOTICE_KIND to payload.category),
                    )

                    is BlockPayload.Attachment -> MessageBlock(
                        blockId = block.blockId,
                        kind = MessageBlockKind.Attachment,
                        text = payload.name,
                        fields = attachmentFields(payload),
                    )

                }
            },
            sequence = 0,
            origin = item.attemptId?.let { AttemptRef(0, AttemptId(it)) },
            createdAtMillis = item.authoredAtUnixMs,
        ),
    )

    private fun approval(item: ApprovalItem): PendingApproval = PendingApproval(
        approvalId = item.approvalId,
        title = item.toolName,
        body = item.reason,
        guard = item.toGuard(),
        expiresAtMillis = item.expiresAtUnixMs.takeIf { it > 0 },
    )

    private fun batch(item: AppQuestionBatchView): QuestionBatch = QuestionBatch(
        batchId = item.batchId,
        questions = item.questions.map { question ->
            Question(
                questionId = question.id,
                kind = when {
                    question.options.isEmpty() -> QuestionKind.Open
                    question.multiSelect -> QuestionKind.MultiChoice
                    else -> QuestionKind.SingleChoice
                },
                prompt = question.question,
                options = question.options.map { option ->
                    QuestionOption(
                        optionId = option.label,
                        label = option.label,
                        description = option.description,
                    )
                },
                allowOpenAnswer = question.multiSelect,
            )
        },
        guard = item.toGuard(),
    )

    private fun queueItem(item: QueueItemView): PendingQueueItem = PendingQueueItem(
        itemId = item.itemId,
        text = item.text,
        guard = item.toGuard(),
        steerable = item.actions.contains(QueueItemAction.PROMOTE),
    )

    @Synchronized
    private fun clearLivePreview() {
        live.reset()
        refreshPreview()
    }

    @Synchronized
    private fun applyDelta(delta: LiveDelta) {
        val session = when (delta) {
            is LiveDelta.TextDelta -> delta.session
            is LiveDelta.ReasoningDelta -> delta.session
            is LiveDelta.ToolDelta -> delta.session
            is LiveDelta.BlockFinished -> delta.session
            is LiveDelta.AttemptEnded -> delta.session
            is LiveDelta.MessageCommitted -> delta.session
            is LiveDelta.PreviewCleared -> delta.session
            else -> null
        }
        val active = scoped ?: return
        if (session != null &&
            (session.hostId != active.host.hostId.value || session.sessionId != active.sessionId.value)
        ) {
            return
        }
        when (delta) {
            is LiveDelta.TextDelta -> {
                live.text(delta.attemptId, delta.blockId, delta.chunk, delta.replace)
                refreshPreview()
            }

            is LiveDelta.ReasoningDelta -> {
                live.reasoning(delta.attemptId, delta.blockId, delta.chunk, delta.replace)
                refreshPreview()
            }

            is LiveDelta.ToolDelta -> {
                live.tool(delta)
                refreshPreview()
            }

            is LiveDelta.MessageCommitted, is LiveDelta.AttemptEnded,
            is LiveDelta.PreviewCleared -> {
                live.reset()
                refreshPreview()
            }

            else -> Unit
        }
    }

    private fun refreshPreview() {
        val current = _state.value
        val committed = current.items.filterNot {
            it is StreamingPreviewItem || it is ToolActivityItem
        }
        _state.value = current.copy(
            items = committed + live.previewItems() + live.toolItems(),
        )
    }

    private fun offlineFailure() = CoreFailure("unavailable", "The host is unavailable.", retryable = true)

    private data class FollowRequest(
        val sendId: SendId,
        val startedAt: Long,
        val known: Set<String>,
    )

    private companion object {
        const val FOLLOW_TIMEOUT_MS = 30_000L
        const val DRAFT_DEBOUNCE_MILLIS = 120L
    }
}

private fun DeliveryMode.toChoice(): AppDeliveryChoice = when (this) {
    DeliveryMode.Queue -> AppDeliveryChoice.QUEUE
    DeliveryMode.StartIfIdle -> AppDeliveryChoice.SEND
    DeliveryMode.Steer -> AppDeliveryChoice.STEER
    DeliveryMode.Send -> AppDeliveryChoice.SEND
}

private fun AppDeliveryChoice?.toMode(): DeliveryMode = when (this) {
    AppDeliveryChoice.QUEUE -> DeliveryMode.Queue
    AppDeliveryChoice.SEND -> DeliveryMode.StartIfIdle
    AppDeliveryChoice.STEER -> DeliveryMode.Steer
    null -> DeliveryMode.Queue
}

private fun ItemRole.toRole(): MessageRole = when (this) {
    ItemRole.USER -> MessageRole.User
    ItemRole.ASSISTANT -> MessageRole.Assistant
    ItemRole.TOOL -> MessageRole.Tool
    ItemRole.NOTICE, ItemRole.SYSTEM -> MessageRole.System
}

private fun com.whalerein.android.corebridge.LoadStatus.toStatus(): ConversationStatus = when (this) {
    com.whalerein.android.corebridge.LoadStatus.LOADING -> ConversationStatus.Loading
    com.whalerein.android.corebridge.LoadStatus.IDLE -> ConversationStatus.Loading
    com.whalerein.android.corebridge.LoadStatus.READY -> ConversationStatus.Ready
    com.whalerein.android.corebridge.LoadStatus.FAILED -> ConversationStatus.Failed
}

private fun ToolRunState.toActivityState(): ToolActivityState = when (this) {
    ToolRunState.PREPARING -> ToolActivityState.Pending
    ToolRunState.RUNNING -> ToolActivityState.Running
    ToolRunState.SUCCEEDED -> ToolActivityState.Completed
    ToolRunState.FAILED -> ToolActivityState.Failed
    else -> ToolActivityState.Unknown
}

/** Live preview blocks keyed by `(attemptId, blockId)` in insertion order. */
private class PreviewAccumulator {
    private val blocks = LinkedHashMap<Pair<String, String>, PreviewValue>()
    private val tools = LinkedHashMap<String, ToolActivity>()
    private var order = 0L

    fun reset() {
        blocks.clear()
        tools.clear()
    }

    fun text(attemptId: String, blockId: String, chunk: String, replace: Boolean) {
        update(attemptId, blockId, PreviewKind.TEXT, chunk, replace)
    }

    fun reasoning(attemptId: String, blockId: String, chunk: String, replace: Boolean) {
        update(attemptId, blockId, PreviewKind.REASONING, chunk, replace)
    }

    private fun update(
        attemptId: String,
        blockId: String,
        kind: PreviewKind,
        chunk: String,
        replace: Boolean,
    ) {
        val key = attemptId to blockId
        val existing = blocks[key]
        blocks[key] = PreviewValue(
            attemptId = attemptId,
            blockId = blockId,
            kind = kind,
            text = if (replace || existing == null) chunk else existing.text + chunk,
            order = existing?.order ?: order++,
        )
    }

    fun tool(delta: LiveDelta.ToolDelta) {
        tools[delta.callId] = ToolActivity(
            callId = delta.callId,
            name = delta.name,
            state = delta.state.toActivityState(),
            summary = delta.summary.orEmpty(),
        )
    }

    fun previewItems(): List<ConversationItem> = blocks.values.map { value ->
        StreamingPreviewItem(
            PreviewBlock(
                attempt = AttemptRef(0, AttemptId(value.attemptId)),
                blockId = value.blockId,
                kind = if (value.kind == PreviewKind.REASONING) {
                    MessageBlockKind.Reasoning
                } else {
                    MessageBlockKind.Text
                },
                text = value.text,
                incomplete = true,
                order = value.order,
            ),
        )
    }

    fun toolItems(): List<ConversationItem> = tools.values.map { ToolActivityItem(it) }
}

private data class PreviewValue(
    val attemptId: String,
    val blockId: String,
    val kind: PreviewKind,
    val text: String,
    val order: Long,
)

/** Project Core's attachment transfers for one session onto stable content keys. */
internal fun projectAttachmentTransfers(
    session: AppSessionRef,
    transfers: List<AttachmentTransfer>,
): Map<String, CachedAttachment> = buildMap {
    transfers.forEach { transfer ->
        if (transfer.session != session) return@forEach
        val cached = transfer.toCachedAttachment()
        put(cached.transferKey, cached)
    }
}

/** Bridge mapping for one tool-result attachment part. */
private fun AppToolAttachment.toRenderedAttachment(): RenderedAttachment = RenderedAttachment(
    attachmentId = reference,
    name = name,
    available = available,
    cacheKey = cacheKey,
    width = width.toInt(),
    height = height.toInt(),
    localPath = localPath,
    mediaType = mediaType,
    size = size.toLong(),
)
