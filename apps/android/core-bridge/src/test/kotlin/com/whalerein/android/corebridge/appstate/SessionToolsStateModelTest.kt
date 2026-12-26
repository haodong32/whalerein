package com.whalerein.android.corebridge.appstate

import com.whalerein.android.state.conversation.ModelsUiState
import com.whalerein.android.state.conversation.QueueUiState
import com.whalerein.android.state.conversation.ToolsOperationState
import com.whalerein.android.state.core.HostId
import com.whalerein.android.state.core.HostRef
import com.whalerein.android.state.core.InstanceId
import com.whalerein.android.state.core.SessionId
import com.whalerein.android.state.core.SessionRef
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.StoreScope
import kotlinx.coroutines.delay

class SessionToolsStateModelTest {
    private fun session(id: String) = SessionRef(
        HostRef(InstanceId("local"), HostId("host-local")),
        SessionId(id),
    )

    @Test
    fun `model picker projects choices and selects a model`() = runBlocking {
        val bridge = AppControllerBridge.scenario("management.model-picker")
        val model = SessionToolsStateModel(bridge)
        try {
            bridge.dispatch(
                AppAction.OpenConversation(
                    com.whalerein.android.corebridge.SessionRef("host-local", "session-models"),
                ),
            )
            model.open(session("session-models"))
            val ready = withTimeout(5_000) {
                model.state.first { it.models is ModelsUiState.Ready }
            }
            val models = ready.models as ModelsUiState.Ready
            assertEquals(3, models.models.size)
            assertTrue(models.currentModelId != null)
            val target = models.models.first { !it.current }.modelId
            model.selectModel(target)
            val applied = withTimeout(5_000) {
                model.state.first { it.operation is ToolsOperationState.Applied }
            }
            assertTrue(applied.operation is ToolsOperationState.Applied)
        } finally {
            model.close()
            bridge.close()
        }
    }

    @Test
    fun `select model after route move fails typed not open`() = runBlocking {
        val bridge = AppControllerBridge.scenario("management.model-picker")
        val model = SessionToolsStateModel(bridge)
        try {
            bridge.dispatch(
                AppAction.OpenConversation(
                    com.whalerein.android.corebridge.SessionRef("host-local", "session-models"),
                ),
            )
            model.open(session("session-models"))
            val ready = withTimeout(5_000) {
                model.state.first { it.models is ModelsUiState.Ready }
            }
            val target = (ready.models as ModelsUiState.Ready).models.first { !it.current }.modelId
            bridge.dispatch(AppAction.CloseConversation)
            model.selectModel(target)
            val failed = withTimeout(5_000) {
                model.state.first { it.operation is ToolsOperationState.Failed }
            }
            val operation = failed.operation as ToolsOperationState.Failed
            assertEquals("not_open", operation.failure.code)
        } finally {
            model.close()
            bridge.close()
        }
    }

    @Test
    fun `select model after close snapshot is observed fails typed not open`() = runBlocking {
        val bridge = AppControllerBridge.scenario("management.model-picker")
        val model = SessionToolsStateModel(bridge)
        try {
            bridge.dispatch(
                AppAction.OpenConversation(
                    com.whalerein.android.corebridge.SessionRef("host-local", "session-models"),
                ),
            )
            model.open(session("session-models"))
            val ready = withTimeout(5_000) {
                model.state.first { it.models is ModelsUiState.Ready }
            }
            val target = (ready.models as ModelsUiState.Ready).models.first { !it.current }.modelId
            bridge.dispatch(AppAction.CloseConversation)
            bridge.refresh(StoreScope.SESSION_MANAGEMENT)
            delay(50)
            model.selectModel(target)
            val failed = withTimeout(5_000) {
                model.state.first { it.operation is ToolsOperationState.Failed }
            }
            val operation = failed.operation as ToolsOperationState.Failed
            assertEquals("not_open", operation.failure.code)
        } finally {
            model.close()
            bridge.close()
        }
    }

    @Test
    fun `queue projects the conversation pending items`() = runBlocking {
        val bridge = AppControllerBridge.scenario("conversation.idle-ready")
        val model = SessionToolsStateModel(bridge)
        try {
            bridge.dispatch(
                AppAction.OpenConversation(
                    com.whalerein.android.corebridge.SessionRef("host-local", "session-idle"),
                ),
            )
            model.open(session("session-idle"))
            val ready = withTimeout(5_000) {
                model.state.first { it.queue is QueueUiState.Ready }
            }
            assertTrue((ready.queue as QueueUiState.Ready).items.isEmpty())
        } finally {
            model.close()
            bridge.close()
        }
    }
}
