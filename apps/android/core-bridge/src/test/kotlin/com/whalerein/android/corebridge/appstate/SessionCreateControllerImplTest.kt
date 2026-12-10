package com.whalerein.android.corebridge.appstate

import com.whalerein.android.state.conversation.CreateSessionInput
import com.whalerein.android.state.conversation.CreateSessionUiState
import com.whalerein.android.state.core.HostId
import com.whalerein.android.state.core.HostRef
import com.whalerein.android.state.core.InstanceId
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class SessionCreateControllerImplTest {
    @Test
    fun `create returns the confirmed session identity`() = runBlocking {
        val bridge = AppControllerBridge.scenario("sessions.multi-workspace")
        val controller = SessionCreateControllerImpl(bridge)
        try {
            controller.create(
                HostRef(InstanceId("local"), HostId("host-local")),
                CreateSessionInput(),
            )
            val created = withTimeout(5_000) {
                controller.state.first { it is CreateSessionUiState.Created }
            } as CreateSessionUiState.Created
            assertTrue(created.session.sessionId.value.startsWith("session-created"))
        } finally {
            controller.close()
            bridge.close()
        }
    }
}
