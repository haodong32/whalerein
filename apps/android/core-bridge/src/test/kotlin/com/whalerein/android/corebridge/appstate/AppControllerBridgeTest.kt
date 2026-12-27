package com.whalerein.android.corebridge.appstate

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import java.util.concurrent.atomic.AtomicBoolean
import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.AppDeliveryChoice
import com.whalerein.android.corebridge.StoreScope
import com.whalerein.android.corebridge.StoreSnapshot

class AppControllerBridgeTest {
    @Test
    fun `scenario controller projects every store`() = runBlocking {
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        try {
            val snapshot = bridge.snapshot.value
            assertTrue(snapshot is StoreSnapshot.All)
            val all = (snapshot as StoreSnapshot.All).v1
            assertEquals(2, all.conversation.timeline.size)
            assertEquals(1, all.conversation.approvals.size)
            assertEquals(2, all.sessionList.rows.size)
            assertNotNull(all.sessionManagement.catalog)
            assertEquals("conversation.idle-ready", bridge.scenarioId)
        } finally {
            bridge.close()
        }
    }

    @Test
    fun `dispatch sends through the shared composer`() = runBlocking {
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        try {
            bridge.dispatchScoped(
                com.whalerein.android.corebridge.SessionRef("host-local", "session-idle"),
                AppAction.SendMessage(text = "hello", delivery = AppDeliveryChoice.QUEUE),
            )
            val conversation = (bridge.snapshot.value as StoreSnapshot.Conversation).v1
            assertEquals(3, conversation.timeline.size)
        } finally {
            bridge.close()
        }
    }


    @Test
    fun `conversation snapshot reads its scope without replacing the shared view`() {
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        try {
            val conversation = bridge.conversationSnapshot()
            assertNotNull(conversation)
            assertEquals("session-idle", conversation?.session?.sessionId)
            assertEquals(2, conversation?.timeline?.size)
            // The shared view still carries the initial all-store document.
            assertTrue(bridge.snapshot.value is StoreSnapshot.All)
        } finally {
            bridge.close()
        }
    }

    @Test
    fun `unknown scenario fails without a controller`() {
        val error = runCatching {
            AppControllerBridge.scenario("missing")
        }.exceptionOrNull()
        assertNotNull(error)
    }

    @Test
    fun `refresh reads one scope`() = runBlocking {
        val bridge = AppControllerBridge.scenario("management.model-picker")
        try {
            bridge.refresh(StoreScope.SESSION_MANAGEMENT)
            val management = (bridge.snapshot.value as StoreSnapshot.SessionManagement).v1
            assertEquals(1, management.picker?.groups?.size)
            assertEquals(2, management.picker?.groups?.firstOrNull()?.models?.size)
        } finally {
            bridge.close()
        }
    }

    @Test
    fun `per-scope flows stay isolated when another scope refreshes`() = runBlocking {
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        try {
            val initialConversation = bridge.conversation.value
            assertNotNull(initialConversation)
            assertEquals(2, initialConversation?.timeline?.size)

            bridge.refresh(StoreScope.SESSION_MANAGEMENT)
            assertTrue(bridge.snapshot.value is StoreSnapshot.SessionManagement)
            // Refreshing SessionManagement updates the shared last-emission slot
            // without displacing the dedicated Conversation StateFlow.
            assertEquals(initialConversation, bridge.conversation.value)
            assertNotNull(bridge.sessionManagement.value)
            assertNotNull(bridge.sessionList.value)
        } finally {
            bridge.close()
        }
    }

    @Test
    fun `dispatchScoped waits for in-flight open conversation before dispatching`() = runBlocking {
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        val target = com.whalerein.android.corebridge.SessionRef("host-local", "session-idle")
        val openEntered = CompletableDeferred<Unit>()
        val releaseOpen = CompletableDeferred<Unit>()
        val sendStarted = AtomicBoolean(false)
        bridge.dispatchBefore = { action ->
            when (action) {
                is AppAction.OpenConversation -> {
                    openEntered.complete(Unit)
                    releaseOpen.await()
                }
                is AppAction.SendMessage -> sendStarted.set(true)
                else -> Unit
            }
        }
        try {
            val openJob = launch(Dispatchers.Default) {
                bridge.dispatch(AppAction.OpenConversation(target))
            }
            withTimeout(5_000) { openEntered.await() }
            val sendJob = launch(Dispatchers.Default) {
                bridge.dispatchScoped(
                    target,
                    AppAction.SendMessage(text = "after-open", delivery = AppDeliveryChoice.QUEUE),
                )
            }
            delay(100)
            assertFalse(sendStarted.get(), "SendMessage must wait while OpenConversation is in flight")
            releaseOpen.complete(Unit)
            withTimeout(5_000) {
                openJob.join()
                sendJob.join()
            }
            assertTrue(sendStarted.get())
            assertEquals(3, bridge.conversation.value?.timeline?.size)
        } finally {
            releaseOpen.complete(Unit)
            bridge.close()
        }
    }
}
