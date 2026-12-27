// Thin Kotlin bridge over the shared Rust application state machine.
//
// The bridge owns no business policy: it forwards user intents to
// `MobileAppController`, exposes the immutable store snapshots it receives and
// republishes live deltas. Every rule (delivery choice, effective model,
// history merge, approvals, recovery) is decided in Core's `app_state` module.

package com.whalerein.android.corebridge.appstate

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.AppStateObserver
import com.whalerein.android.corebridge.AttachmentsSnapshot
import com.whalerein.android.corebridge.CloudSnapshot
import com.whalerein.android.corebridge.ConversationSnapshot
import com.whalerein.android.corebridge.DiagnosticsSnapshot
import com.whalerein.android.corebridge.LiveDelta
import com.whalerein.android.corebridge.MobileAppController
import com.whalerein.android.corebridge.SessionListSnapshot
import com.whalerein.android.corebridge.SessionManagementSnapshot
import com.whalerein.android.corebridge.SessionRef as AppSessionRef
import com.whalerein.android.corebridge.ShellSnapshot
import com.whalerein.android.corebridge.StoreScope
import com.whalerein.android.corebridge.StoreSnapshot

/**
 * One cross-platform application controller for the Android client.
 *
 * Each store scope is published on its own monotonic [StateFlow] so multi-scope
 * mutations from Core (for example `Conversation` + `SessionManagement`) cannot
 * conflate and drop another scope's update. [snapshot] remains for callers that
 * observe the raw last emission, and [live] carries high-frequency deltas.
 */
class AppControllerBridge private constructor(
    private val controller: MobileAppController,
) : AutoCloseable {
    private data class OpenBarrier(
        val session: AppSessionRef?,
        val settled: CompletableDeferred<Unit> = CompletableDeferred(),
    )

    private val _snapshot = MutableStateFlow<StoreSnapshot?>(null)
    val snapshot: StateFlow<StoreSnapshot?> = _snapshot.asStateFlow()

    private val _shell = MutableStateFlow<ShellSnapshot?>(null)
    val shell: StateFlow<ShellSnapshot?> = _shell.asStateFlow()

    private val _sessionList = MutableStateFlow<SessionListSnapshot?>(null)
    val sessionList: StateFlow<SessionListSnapshot?> = _sessionList.asStateFlow()

    private val _conversation = MutableStateFlow<ConversationSnapshot?>(null)
    val conversation: StateFlow<ConversationSnapshot?> = _conversation.asStateFlow()

    private val _sessionManagement = MutableStateFlow<SessionManagementSnapshot?>(null)
    val sessionManagement: StateFlow<SessionManagementSnapshot?> = _sessionManagement.asStateFlow()

    private val _attachments = MutableStateFlow<AttachmentsSnapshot?>(null)
    val attachments: StateFlow<AttachmentsSnapshot?> = _attachments.asStateFlow()

    private val _diagnostics = MutableStateFlow<DiagnosticsSnapshot?>(null)
    val diagnostics: StateFlow<DiagnosticsSnapshot?> = _diagnostics.asStateFlow()

    private val _live = MutableSharedFlow<LiveDelta>(extraBufferCapacity = 128)
    val live: SharedFlow<LiveDelta> = _live.asSharedFlow()

    private val openBarrierLock = Any()
    private var activeOpenBarrier: OpenBarrier? = null

    private val observer = object : AppStateObserver {
        override fun onSnapshot(snapshot: StoreSnapshot) {
            publishSnapshot(snapshot)
        }

        override fun onDelta(delta: LiveDelta) {
            _live.tryEmit(delta)
        }
    }

    private val subscription: ULong = controller.subscribe(observer)
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)

    init {
        refresh()
    }

    @Synchronized
    internal fun publishSnapshot(snapshot: StoreSnapshot) {
        _snapshot.value = snapshot
        when (snapshot) {
            is StoreSnapshot.All -> {
                updateIfNotOlder(_shell, snapshot.v1.shell) { it.revision }
                updateIfNotOlder(_sessionList, snapshot.v1.sessionList) { it.revision }
                updateIfNotOlder(_conversation, snapshot.v1.conversation) { it.revision }
                updateIfNotOlder(_sessionManagement, snapshot.v1.sessionManagement) { it.revision }
                updateIfNotOlder(_attachments, snapshot.v1.attachments) { it.revision }
                updateIfNotOlder(_diagnostics, snapshot.v1.diagnostics) { it.revision }
            }
            is StoreSnapshot.Shell ->
                updateIfNotOlder(_shell, snapshot.v1) { it.revision }
            is StoreSnapshot.SessionList ->
                updateIfNotOlder(_sessionList, snapshot.v1) { it.revision }
            is StoreSnapshot.Conversation ->
                updateIfNotOlder(_conversation, snapshot.v1) { it.revision }
            is StoreSnapshot.SessionManagement ->
                updateIfNotOlder(_sessionManagement, snapshot.v1) { it.revision }
            is StoreSnapshot.Attachments ->
                updateIfNotOlder(_attachments, snapshot.v1) { it.revision }
            is StoreSnapshot.Diagnostics ->
                updateIfNotOlder(_diagnostics, snapshot.v1) { it.revision }
        }
    }

    private inline fun <T> updateIfNotOlder(
        flow: MutableStateFlow<T?>,
        incoming: T,
        revisionOf: (T) -> ULong,
    ) {
        val current = flow.value
        if (current == null || revisionOf(incoming) >= revisionOf(current)) {
            flow.value = incoming
        }
    }

    /**
     * Marks a conversation lifecycle transition (open/reconnect/pause) as in
     * flight before its coroutine starts so scoped actions targeting [session]
     * wait for the new Core generation instead of racing with it.
     */
    internal fun beginConversationLifecycle(session: AppSessionRef?): CompletableDeferred<Unit> {
        val gate = CompletableDeferred<Unit>()
        synchronized(openBarrierLock) {
            activeOpenBarrier = OpenBarrier(session, gate)
        }
        return gate
    }

    internal fun completeConversationLifecycle(gate: CompletableDeferred<Unit>) {
        synchronized(openBarrierLock) {
            if (activeOpenBarrier?.settled === gate) {
                activeOpenBarrier = null
            }
        }
        gate.complete(Unit)
    }

    private suspend fun awaitConversationLifecycle(session: AppSessionRef) {
        while (true) {
            val gate = synchronized(openBarrierLock) {
                val current = activeOpenBarrier
                if (current != null && (current.session == null || current.session == session)) {
                    current.settled
                } else {
                    null
                }
            } ?: return
            gate.await()
        }
    }

    val scenarioId: String?
        get() = controller.scenarioId()

    /** Re-read one scope synchronously. */
    fun refresh(scope: StoreScope = StoreScope.ALL) {
        publishSnapshot(controller.snapshot(scope))
    }

    /**
     * Read the conversation store without replacing the shared snapshot.
     *
     * Auxiliary readers (attachment metadata, deep links) need the active
     * conversation while a screen may have last published another scope.
     */
    fun conversationSnapshot(): ConversationSnapshot? =
        (controller.snapshot(StoreScope.CONVERSATION) as? StoreSnapshot.Conversation)?.v1

    /** Latest shell projection, including Host connection rows and the default Host. */
    fun shellSnapshot(): ShellSnapshot? =
        (controller.snapshot(StoreScope.SHELL) as? StoreSnapshot.Shell)?.v1

    /** Cloud account, sign-in attempt, app sessions and directory. */
    fun cloudSnapshot(): CloudSnapshot? = shellSnapshot()?.cloud

    /** Latest session inventory projection. */
    fun sessionListSnapshot(): SessionListSnapshot? =
        (controller.snapshot(StoreScope.SESSION_LIST) as? StoreSnapshot.SessionList)?.v1

    /** Latest session-management projection (details, Agents, catalog, mutations). */
    fun sessionManagementSnapshot(): SessionManagementSnapshot? =
        (controller.snapshot(StoreScope.SESSION_MANAGEMENT) as? StoreSnapshot.SessionManagement)?.v1

    /** Latest attachment projection (transfers and described metadata). */
    fun attachmentsSnapshot(): AttachmentsSnapshot? =
        (controller.snapshot(StoreScope.ATTACHMENTS) as? StoreSnapshot.Attachments)?.v1

    /** Latest redacted diagnostics capture and export manifest. */
    fun diagnosticsSnapshot(): DiagnosticsSnapshot? =
        (controller.snapshot(StoreScope.DIAGNOSTICS) as? StoreSnapshot.Diagnostics)?.v1

    /** Read one persisted draft without changing the open conversation. */
    fun readDraft(hostId: String, sessionId: String): String? =
        controller.readDraft(hostId, sessionId)

    /**
     * Dispatch one intent. The blocking UniFFI call runs on the IO dispatcher so
     * callers can invoke it from the main thread.
     */
    internal var dispatchBefore: (suspend (AppAction) -> Unit)? = null

    suspend fun dispatch(action: AppAction) {
        val directGate = if (action is AppAction.OpenConversation) {
            synchronized(openBarrierLock) {
                val current = activeOpenBarrier
                if (current != null && current.session == action.session) {
                    null
                } else {
                    val gate = CompletableDeferred<Unit>()
                    activeOpenBarrier = OpenBarrier(action.session, gate)
                    gate
                }
            }
        } else {
            null
        }
        try {
            withContext(Dispatchers.IO) {
                dispatchBefore?.invoke(action)
                controller.dispatch(action)
            }
        } finally {
            if (directGate != null) {
                completeConversationLifecycle(directGate)
            }
        }
    }

    /**
     * Dispatch one intent only while `session` is still the open conversation.
     * Waits for any in-flight open/reconnect transition targeting `session` so
     * the read generation matches the newly opened lifecycle.
     */
    suspend fun dispatchScoped(session: AppSessionRef, action: AppAction) {
        awaitConversationLifecycle(session)
        withContext(Dispatchers.IO) {
            dispatchBefore?.invoke(action)
            val conversation = conversationSnapshot()
            val generation = conversation
                ?.takeIf { it.session == session }
                ?.generation
                ?: 0uL
            controller.dispatchScoped(session, generation, action)
        }
    }

    fun shutdown() {
        controller.shutdown()
    }

    /**
     * Fire-and-forget an intent that must outlive a screen's own scope, such as
     * closing the conversation watch during disposal.
     */
    fun dispatchDetached(action: AppAction) {
        scope.launch { runCatching { controller.dispatch(action) } }
    }

    fun closeConversation() {
        dispatchDetached(AppAction.CloseConversation)
    }

    override fun close() {
        synchronized(openBarrierLock) {
            activeOpenBarrier?.settled?.complete(Unit)
            activeOpenBarrier = null
        }
        scope.cancel()
        controller.unsubscribe(subscription)
        controller.close()
    }

    companion object {
        /** Deterministic scenario controller for tests, previews and Debug. */
        fun scenario(scenarioId: String): AppControllerBridge =
            AppControllerBridge(MobileAppController.scenario(scenarioId))

        /** Controller over an already-open application controller. */
        fun live(controller: MobileAppController): AppControllerBridge =
            AppControllerBridge(controller)

        /** Deterministic JSON fixture controller, used by tests and previews. */
        internal fun fixture(json: String): AppControllerBridge =
            AppControllerBridge(MobileAppController.fixture(json))
    }
}
