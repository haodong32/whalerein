package com.whalerein.android.corebridge.appstate

import com.whalerein.android.state.conversation.SessionListStatus
import com.whalerein.android.state.core.HostId
import com.whalerein.android.state.core.HostRef
import com.whalerein.android.state.core.InstanceId
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class SessionListFeedImplTest {
    @Test
    fun `scenario inventory hides archived sessions by default`() = runBlocking {
        val bridge = AppControllerBridge.scenario("sessions.multi-workspace")
        val feed = SessionListFeedImpl(bridge)
        try {
            feed.open(HostRef(InstanceId("local"), HostId("host-local")))
            val state = withTimeout(5_000) {
                feed.state.first { it.status == SessionListStatus.Ready }
            }
            assertEquals(3, state.sessions.size)
            assertTrue(state.sessions.none { it.sessionId.value == "session-archived" })
            assertEquals("Alpha task", state.sessions.first().title)
        } finally {
            feed.close()
            bridge.close()
        }
    }

    @Test
    fun `refresh keeps the active host scope`() = runBlocking {
        val bridge = AppControllerBridge.scenario("sessions.multi-workspace")
        val feed = SessionListFeedImpl(bridge)
        try {
            feed.open(HostRef(InstanceId("local"), HostId("host-local")))
            withTimeout(5_000) { feed.state.first { it.status == SessionListStatus.Ready } }
            feed.refresh()
            val refreshed = withTimeout(5_000) {
                feed.state.first { it.status == SessionListStatus.Ready && it.sessions.size == 3 }
            }
            assertEquals("host-local", refreshed.host?.hostId?.value)
        } finally {
            feed.close()
            bridge.close()
        }
    }
}
