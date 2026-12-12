package com.whalerein.android.corebridge.appstate

import com.whalerein.android.state.conversation.ForkSessionUiState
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

class SessionForkControllerImplTest {
    @Test
    fun `fork reports the child of the explicit session`() = runBlocking {
        val bridge = AppControllerBridge.scenario("sessions.multi-workspace")
        val controller = SessionForkControllerImpl(bridge)
        try {
            val host = HostRef(InstanceId("local"), HostId("host-local"))
            controller.fork(SessionRef(host, SessionId("session-a")))
            val forked = withTimeout(5_000) {
                controller.state.first { it is ForkSessionUiState.Forked }
            } as ForkSessionUiState.Forked
            assertEquals("session-a-fork", forked.child.sessionId.value)
            assertTrue(forked.workingDirectoryAvailable)
            controller.reset()
            // Any subsequent SessionManagement update for the same session must not re-emit Forked.
            bridge.dispatch(
                com.whalerein.android.corebridge.AppAction.LoadSessionDetails(
                    com.whalerein.android.corebridge.SessionRef("host-local", "session-a"),
                ),
            )
            kotlinx.coroutines.delay(150)
            assertEquals(
                ForkSessionUiState.Idle,
                controller.state.value,
                "reset must clear scope so later session management snapshots do not re-emit Forked",
            )
        } finally {
            controller.close()
            bridge.close()
        }
    }
}
