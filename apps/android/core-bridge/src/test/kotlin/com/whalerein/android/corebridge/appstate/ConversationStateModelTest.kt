package com.whalerein.android.corebridge.appstate

import com.whalerein.android.state.conversation.CommittedMessageItem
import com.whalerein.android.state.conversation.ConversationStatus
import com.whalerein.android.state.conversation.DeliveryMode
import com.whalerein.android.state.conversation.HistoryPagerStatus
import com.whalerein.android.state.conversation.DraftPort
import com.whalerein.android.state.conversation.PendingSendRecord
import com.whalerein.android.state.conversation.PendingEntryUiState
import com.whalerein.android.state.conversation.PendingItem
import com.whalerein.android.state.conversation.SendUiState
import com.whalerein.android.state.conversation.StreamingPreviewItem
import com.whalerein.android.state.conversation.ToolActivityItem
import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.LiveDelta
import com.whalerein.android.corebridge.ToolRunState
import com.whalerein.android.corebridge.ports.toGuard
import com.whalerein.android.state.conversation.WaitUiState
import com.whalerein.android.state.core.HostId
import com.whalerein.android.state.core.Outcome
import com.whalerein.android.state.core.InstanceId
import com.whalerein.android.state.core.HostRef
import com.whalerein.android.state.core.SessionId
import com.whalerein.android.state.core.SessionRef
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import java.util.concurrent.atomic.AtomicReference

class ConversationStateModelTest {
    private fun session() = SessionRef(
        HostRef(InstanceId("local"), HostId("host-local")),
        SessionId("session-idle"),
    )

    @Test
    fun `snapshot projects the ready conversation`() = runBlocking {
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        val model = ConversationStateModel(bridge)
        try {
            model.open(session())
            val state = withTimeout(5_000) {
                model.state.first { it.status == ConversationStatus.Ready && it.items.size == 2 }
            }
            assertEquals(2, state.items.size)
            assertTrue(state.items.all { it is CommittedMessageItem }, "items: ${state.items}")
            assertEquals(DeliveryMode.Queue, state.composer.mode)
            val pending = withTimeout(5_000) {
                model.state.first {
                    (it.pendingEntry as? PendingEntryUiState.Current)?.items?.size == 2
                }
            }.pendingEntry
            assertTrue(pending is PendingEntryUiState.Current, "pending: $pending")
            assertEquals(2, (pending as PendingEntryUiState.Current).items.size)
            assertTrue(pending.items.any { it is PendingItem.Approval }, "pending: ${pending.items}")
            assertTrue(pending.items.any { it is PendingItem.Questions })
        } finally {
            model.close()
            bridge.close()
        }
    }

    @Test
    fun `submitting sends through the shared composer and settles`() = runBlocking {
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        val model = ConversationStateModel(bridge)
        try {
            model.open(session())
            withTimeout(5_000) { model.state.first { it.status == ConversationStatus.Ready } }
            model.updateDraft("hello")
            model.submit()
            val settled = withTimeout(5_000) {
                model.state.first { it.send is SendUiState.ReceiptOnly && it.items.size == 3 }
            }
            assertEquals(3, settled.items.size)
            assertEquals("", settled.composer.text)
            assertTrue(settled.items.last() is CommittedMessageItem)
        } finally {
            model.close()
            bridge.close()
        }
    }

    @Test
    fun `submit waits for in-flight open conversation before sending`() = runBlocking {
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        val openEntered = CompletableDeferred<Unit>()
        val releaseOpen = CompletableDeferred<Unit>()
        val sendEntered = CompletableDeferred<Unit>()
        bridge.dispatchBefore = { action ->
            when (action) {
                is AppAction.OpenConversation -> {
                    openEntered.complete(Unit)
                    releaseOpen.await()
                }
                is AppAction.SendMessage -> sendEntered.complete(Unit)
                else -> Unit
            }
        }
        val model = ConversationStateModel(bridge)
        try {
            model.open(session())
            withTimeout(5_000) { openEntered.await() }
            withTimeout(5_000) { model.state.first { it.status == ConversationStatus.Ready } }
            model.updateDraft("queued behind open")
            model.submit()
            delay(100)
            assertFalse(sendEntered.isCompleted, "submit must wait until OpenConversation completes")
            releaseOpen.complete(Unit)
            val settled = withTimeout(5_000) {
                model.state.first { it.send is SendUiState.ReceiptOnly && it.items.size == 3 }
            }
            assertTrue(sendEntered.isCompleted)
            assertEquals(3, settled.items.size)
            assertEquals("", settled.composer.text)
            assertTrue(settled.items.last() is CommittedMessageItem)
        } finally {
            releaseOpen.complete(Unit)
            model.close()
            bridge.close()
        }
    }


    @Test
    fun `draft survives leaving and reopening the screen`() = runBlocking {
        val drafts = InMemoryDraftPort()
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        val model = ConversationStateModel(bridge, drafts)
        try {
            model.open(session())
            withTimeout(5_000) { model.state.first { it.status == ConversationStatus.Ready } }
            model.updateDraft("typed draft")
            withTimeout(5_000) {
                while (drafts.text(session()) != "typed draft") delay(20)
                Unit
            }
        } finally {
            model.close()
        }
        // Closing the screen flushes the latest text even if the debounce has
        // not fired yet; the store is the only surviving owner.
        bridge.close()

        val reopenedBridge = AppControllerBridge.scenario("conversation.idle-ready")
        val reopened = ConversationStateModel(reopenedBridge, drafts)
        try {
            reopened.open(session())
            val state = withTimeout(5_000) {
                reopened.state.first { it.composer.text == "typed draft" }
            }
            assertEquals("typed draft", state.composer.text)
        } finally {
            reopened.close()
            reopenedBridge.close()
        }
    }

    @Test
    fun `accepted send clears the persisted draft`() = runBlocking {
        val drafts = InMemoryDraftPort()
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        val model = ConversationStateModel(bridge, drafts)
        try {
            model.open(session())
            withTimeout(5_000) { model.state.first { it.status == ConversationStatus.Ready } }
            model.updateDraft("sent text")
            withTimeout(5_000) {
                while (drafts.text(session()) != "sent text") delay(20)
                Unit
            }
            model.submit()
            withTimeout(5_000) { model.state.first { it.send is SendUiState.ReceiptOnly } }
            withTimeout(5_000) {
                while (drafts.text(session()) != null) delay(20)
                Unit
            }
        } finally {
            model.close()
            bridge.close()
        }
    }

    private fun fixtureSession() = SessionRef(
        HostRef(InstanceId("fixture"), HostId("studio-mac")),
        SessionId("s-001"),
    )

    private fun fixtureJson(extra: String) = """
        {
          "host_id":"studio-mac","active_session":"s-001",
          "sessions":[{"session_id":"s-001","title":"t","cwd":"/w",
            "created_at_unix_ms":1,"updated_at_unix_ms":2,"running":false,
            "agent_available":true,"blank":false,"parent_session_id":"","origin":"native",
            "history_cursor":"","source_capabilities":null,"queued_prompts":0,
            "archived":false,"instance_id":""}],
          "conversation":[{"id":"m1","role":"user","text":"hello","at":10},
            {"id":"m2","role":"assistant","text":"world","at":20}]
          $extra
        }
    """.trimIndent()

    @Test
    fun `cached history replaces the window and marks the cache`() = runBlocking {
        val bridge = AppControllerBridge.fixture(fixtureJson(",\"cached_history\":true"))
        val model = ConversationStateModel(bridge)
        try {
            model.open(fixtureSession())
            withTimeout(5_000) {
                model.state.first { it.status == ConversationStatus.Ready }
            }
            model.loadCached()
            val state = withTimeout(10_000) {
                model.state.first { it.history.cached }
            }
            assertEquals(ConversationStatus.Cached, state.status)
            assertTrue(state.history.status is HistoryPagerStatus.Cached)
            assertTrue(state.history.status.let { it is HistoryPagerStatus.Cached && it.atEnd })
            assertEquals(2, state.items.size)
        } finally {
            model.close()
            bridge.close()
        }
    }

    @Test
    fun `recovering an uncertain send settles the original operation`() = runBlocking {
        val bridge = AppControllerBridge.fixture(fixtureJson(",\"send_uncertain\":true"))
        val model = ConversationStateModel(bridge)
        try {
            model.open(fixtureSession())
            withTimeout(5_000) { model.state.first { it.status == ConversationStatus.Ready } }
            model.updateDraft("ambiguous")
            model.submit()
            val unconfirmed = withTimeout(5_000) {
                model.state.first { it.send is SendUiState.Unconfirmed }
            }
            val sendId = (unconfirmed.send as SendUiState.Unconfirmed).sendId
            model.recoverSend()
            val settled = withTimeout(10_000) {
                model.state.first { it.send is SendUiState.ReceiptOnly }
            }
            assertTrue(settled.send is SendUiState.ReceiptOnly)
            assertTrue(settled.items.any { it is CommittedMessageItem })
            assertTrue(sendId.value.isNotEmpty())
        } finally {
            model.close()
            bridge.close()
        }
    }

    @Test
    fun `content retry recovers the reply after a read failure`() = runBlocking {
        val bridge = AppControllerBridge.fixture(
            fixtureJson(",\"send_uncertain\":true,\"recover_read_fails_once\":true"),
        )
        val model = ConversationStateModel(bridge)
        try {
            model.open(fixtureSession())
            withTimeout(5_000) { model.state.first { it.status == ConversationStatus.Ready } }
            model.updateDraft("ambiguous")
            model.submit()
            withTimeout(5_000) { model.state.first { it.send is SendUiState.Unconfirmed } }
            model.recoverSend()
            val unread = withTimeout(10_000) {
                model.state.first { it.send is SendUiState.ConfirmedUnread }
            }
            assertTrue((unread.send as SendUiState.ConfirmedUnread).canRetry)

            model.retryContentRead()
            val recovered = withTimeout(10_000) {
                model.state.first {
                    it.send is SendUiState.ReceiptOnly &&
                        it.items.any { item ->
                            item is CommittedMessageItem &&
                                item.message.messageId.startsWith("recovered-")
                        }
                }
            }
            assertTrue(recovered.send is SendUiState.ReceiptOnly)
        } finally {
            model.close()
            bridge.close()
        }
    }

    @Test
    fun `wait reports quiescence from the native observation`() = runBlocking {
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        val model = ConversationStateModel(bridge)
        try {
            model.open(session())
            withTimeout(5_000) { model.state.first { it.status == ConversationStatus.Ready } }
            model.waitForQuiescence()
            val state = withTimeout(5_000) {
                model.state.first { it.wait is WaitUiState.Quiescent }
            }
            assertTrue(state.wait is WaitUiState.Quiescent)
        } finally {
            model.close()
            bridge.close()
        }
    }


    @Test
    fun `foreground reattach preserves the draft and transcript`() = runBlocking {
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        val actions = java.util.Collections.synchronizedList(mutableListOf<AppAction>())
        val paused = CompletableDeferred<Unit>()
        val reconnected = CompletableDeferred<Unit>()
        bridge.dispatchBefore = { action ->
            actions += action
            if (action == AppAction.PauseConversation) paused.complete(Unit)
            if (action == AppAction.ReconnectConversation) reconnected.complete(Unit)
        }
        val model = ConversationStateModel(bridge)
        try {
            model.open(session())
            withTimeout(5_000) { model.state.first { it.status == ConversationStatus.Ready } }
            model.updateDraft("kept draft")
            model.detach()
            withTimeout(5_000) { paused.await() }
            model.open(session())
            withTimeout(5_000) { reconnected.await() }
            val state = withTimeout(5_000) {
                model.state.first {
                    it.status == ConversationStatus.Ready && it.items.size == 2
                }
            }
            assertEquals("kept draft", state.composer.text)
            assertTrue(actions.contains(AppAction.PauseConversation))
            assertTrue(actions.contains(AppAction.ReconnectConversation))
            assertEquals(1, actions.count { it is AppAction.OpenConversation })
            assertTrue(actions.none { it is AppAction.CloseConversation })
        } finally {
            model.close()
            bridge.close()
        }
    }

    @Test
    fun `delivery selection follows the shared choices`() = runBlocking {
        val bridge = AppControllerBridge.scenario("conversation.running-tools")
        val model = ConversationStateModel(bridge)
        try {
            model.open(
                SessionRef(
                    HostRef(InstanceId("local"), HostId("host-local")),
                    SessionId("session-running"),
                ),
            )
            withTimeout(5_000) { model.state.first { it.status == ConversationStatus.Ready } }
            model.selectDeliveryMode(DeliveryMode.Steer)
            val state = withTimeout(5_000) {
                model.state.first { it.composer.mode == DeliveryMode.Steer }
            }
            assertEquals(DeliveryMode.Steer, state.composer.mode)
            assertTrue(state.items.none { it is StreamingPreviewItem })
        } finally {
            model.close()
            bridge.close()
        }
    }

    @Test
    fun `foreign live delta does not leak and detach clears stale streaming preview`() = runBlocking {
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        val model = ConversationStateModel(bridge)
        try {
            model.open(session())
            withTimeout(5_000) { model.state.first { it.status == ConversationStatus.Ready } }

            val liveField = bridge.javaClass.getDeclaredField("_live").apply { isAccessible = true }
            @Suppress("UNCHECKED_CAST")
            val liveFlow = liveField.get(bridge) as kotlinx.coroutines.flow.MutableSharedFlow<com.whalerein.android.corebridge.LiveDelta>

            // 1. Foreign session delta must be ignored.
            liveFlow.tryEmit(
                com.whalerein.android.corebridge.LiveDelta.TextDelta(
                    session = com.whalerein.android.corebridge.SessionRef("host-local", "other-session"),
                    attemptId = "a-foreign",
                    blockId = "b-foreign",
                    chunk = "leaked",
                    replace = false,
                    incomplete = false,
                ),
            )
            delay(150)
            assertTrue(
                model.state.value.items.none { it is StreamingPreviewItem },
                "foreign session LiveDelta must not leak into active conversation: ${model.state.value.items}",
            )

            // 2. Active session delta renders preview, and detach + reopen clears stale preview.
            liveFlow.tryEmit(
                com.whalerein.android.corebridge.LiveDelta.TextDelta(
                    session = com.whalerein.android.corebridge.SessionRef("host-local", "session-idle"),
                    attemptId = "a-active",
                    blockId = "b-active",
                    chunk = "streaming",
                    replace = false,
                    incomplete = false,
                ),
            )
            withTimeout(2_000) {
                model.state.first { state -> state.items.any { it is StreamingPreviewItem } }
            }
            model.detach()
            model.open(session())
            delay(150)
            assertTrue(
                model.state.value.items.none { it is StreamingPreviewItem },
                "detach + reopen must clear stale StreamingPreviewItem: ${model.state.value.items}",
            )
        } finally {
            model.close()
            bridge.close()
        }
    }

    @Test
    fun `failed submit restores draft and clears submitting`() = runBlocking {
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        val model = ConversationStateModel(bridge)
        val entered = Channel<AppAction>(Channel.UNLIMITED)
        val release = CompletableDeferred<Unit>()
        bridge.dispatchBefore = { action ->
            if (action is AppAction.SendMessage) {
                entered.trySend(action)
                release.await()
            }
        }
        try {
            model.open(session())
            withTimeout(5_000) { model.state.first { it.status == ConversationStatus.Ready } }
            model.updateDraft("recovered draft")
            model.submit()
            withTimeout(5_000) { entered.receive() }
            bridge.dispatch(AppAction.CloseConversation)
            release.complete(Unit)
            val failed = withTimeout(5_000) {
                model.state.first { it.send is SendUiState.DefiniteFailure }
            }
            val failure = failed.send as SendUiState.DefiniteFailure
            assertEquals("not_open", failure.failure.code)
            assertFalse(failed.composer.submitting)
            assertEquals("recovered draft", failed.composer.text)
        } finally {
            release.complete(Unit)
            model.close()
            bridge.close()
        }
    }

    @Test
    fun `cross session scoped dispatch failures never escape uncaught`() = runBlocking {
        val uncaught = AtomicReference<Throwable?>()
        val previous = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { _, error -> uncaught.set(error) }
        val bridge = AppControllerBridge.scenario("sessions.multi-workspace")
        val model = ConversationStateModel(bridge)
        val entered = Channel<AppAction>(Channel.UNLIMITED)
        val release = CompletableDeferred<Unit>()
        bridge.dispatchBefore = { action ->
            if (action is AppAction.SendMessage || action is AppAction.LoadOlderHistory) {
                entered.trySend(action)
                release.await()
            }
        }
        try {
            val a = SessionRef(HostRef(InstanceId("local"), HostId("host-local")), SessionId("session-a"))
            val b = SessionRef(HostRef(InstanceId("local"), HostId("host-local")), SessionId("session-b"))
            model.open(a)
            withTimeout(5_000) { model.state.first { it.session == a && it.status == ConversationStatus.Ready } }
            model.updateDraft("draft for a")
            model.submit()
            withTimeout(5_000) { entered.receive() }
            model.loadOlder()
            withTimeout(5_000) { entered.receive() }
            model.open(b)
            withTimeout(5_000) { model.state.first { it.session == b && it.status == ConversationStatus.Ready } }
            release.complete(Unit)
            withTimeout(5_000) { model.state.first { !it.composer.submitting } }
            delay(150)
            assertNull(uncaught.get(), "scoped dispatch failure escaped: ${uncaught.get()}")
            assertFalse(model.state.value.composer.submitting)
        } finally {
            release.complete(Unit)
            bridge.dispatchBefore = null
            Thread.setDefaultUncaughtExceptionHandler(previous)
            model.close()
            bridge.close()
        }
    }

    @Test
    fun `preview cleared removes streaming and tool accumulation`() = runBlocking {
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        val model = ConversationStateModel(bridge)
        try {
            model.open(session())
            withTimeout(5_000) { model.state.first { it.status == ConversationStatus.Ready } }
            val liveField = bridge.javaClass.getDeclaredField("_live").apply { isAccessible = true }
            @Suppress("UNCHECKED_CAST")
            val liveFlow = liveField.get(bridge) as MutableSharedFlow<LiveDelta>
            val active = com.whalerein.android.corebridge.SessionRef("host-local", "session-idle")
            liveFlow.tryEmit(
                LiveDelta.TextDelta(
                    session = active,
                    attemptId = "a-preview",
                    blockId = "b-preview",
                    chunk = "stale streaming",
                    replace = false,
                    incomplete = false,
                ),
            )
            liveFlow.tryEmit(
                LiveDelta.ToolDelta(
                    session = active,
                    attemptId = "a-preview",
                    callId = "call-preview",
                    name = "tool",
                    summary = "stale tool",
                    state = ToolRunState.RUNNING,
                    progress = null,
                    failureCode = null,
                ),
            )
            withTimeout(5_000) {
                model.state.first { state ->
                    state.items.any { it is StreamingPreviewItem } &&
                        state.items.any { it is ToolActivityItem }
                }
            }
            liveFlow.tryEmit(LiveDelta.PreviewCleared(active))
            val cleared = withTimeout(5_000) {
                model.state.first { state ->
                    state.items.none { it is StreamingPreviewItem || it is ToolActivityItem }
                }
            }
            assertTrue(cleared.items.none { it is StreamingPreviewItem || it is ToolActivityItem })
        } finally {
            model.close()
            bridge.close()
        }
    }

    @Test
    fun `question guard follows the core guard token`() {
        val batch = com.whalerein.android.corebridge.AppQuestionBatchView(
            batchId = "batch-same",
            phase = "open",
            answerable = true,
            canCancel = true,
            contentUnavailable = false,
            questions = emptyList(),
            guardToken = "guard-one",
        )
        val first = batch.toGuard()
        val second = batch.copy(guardToken = "guard-two").toGuard()
        assertEquals("guard-one", first.value)
        assertEquals("guard-two", second.value)
        assertTrue(first != second)
        val fallback = batch.copy(guardToken = "").toGuard()
        assertEquals("batch-same:open", fallback.value)
    }

}

/** Minimal encrypted-store stand-in shared across model lifetimes. */
private class InMemoryDraftPort : DraftPort {
    private val texts = mutableMapOf<SessionRef, String>()
    private val pending = mutableMapOf<SessionRef, PendingSendRecord>()

    fun text(scope: SessionRef): String? = texts[scope]

    override suspend fun load(scope: SessionRef): Outcome<String?> =
        Outcome.Success(texts[scope])

    override suspend fun save(scope: SessionRef, text: String): Outcome<Unit> {
        texts[scope] = text
        return Outcome.Success(Unit)
    }

    override suspend fun clear(scope: SessionRef): Outcome<Unit> {
        texts.remove(scope)
        return Outcome.Success(Unit)
    }

    override suspend fun savePendingSend(
        scope: SessionRef,
        record: PendingSendRecord,
    ): Outcome<Unit> {
        pending[scope] = record
        return Outcome.Success(Unit)
    }

    override suspend fun loadPendingSend(scope: SessionRef): Outcome<PendingSendRecord?> =
        Outcome.Success(pending[scope])

    override suspend fun clearPendingSend(scope: SessionRef): Outcome<Unit> {
        pending.remove(scope)
        return Outcome.Success(Unit)
    }
}
