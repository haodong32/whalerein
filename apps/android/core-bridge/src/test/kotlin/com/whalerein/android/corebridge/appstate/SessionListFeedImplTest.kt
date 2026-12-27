package com.whalerein.android.corebridge.appstate

import com.whalerein.android.state.conversation.SessionListStatus
import com.whalerein.android.state.core.HostId
import com.whalerein.android.state.core.HostRef
import com.whalerein.android.state.core.InstanceId
import com.whalerein.android.corebridge.AppAction
import kotlinx.coroutines.CompletableDeferred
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

    @Test
    fun `open paints the primed snapshot without waiting for the refresh`() = runBlocking {
        val bridge = AppControllerBridge.scenario("sessions.multi-workspace")
        val host = HostRef(InstanceId("local"), HostId("host-local"))
        // The first screen populates the shared snapshot exactly as `Bootstrap`
        // does before the first frame.
        val priming = SessionListFeedImpl(bridge)
        try {
            priming.open(host)
            withTimeout(5_000) { priming.state.first { it.status == SessionListStatus.Ready } }
        } finally {
            priming.close()
        }

        val release = CompletableDeferred<Unit>()
        bridge.dispatchBefore = { action ->
            if (action is AppAction.LoadSessions) release.await()
        }
        val feed = SessionListFeedImpl(bridge)
        try {
            feed.open(host)
            // No dispatch can have returned yet: the state comes from the
            // primed snapshot, not from a network round trip.
            val primed = feed.state.value
            assertEquals(SessionListStatus.Ready, primed.status)
            assertEquals(3, primed.sessions.size)
            assertEquals(host, primed.host)
        } finally {
            release.complete(Unit)
            feed.close()
            bridge.close()
        }
    }

    @Test
    fun `open skips duplicate LoadSessions when Bootstrap already primed cached inventory`() = runBlocking {
        val bridge = AppControllerBridge.scenario("sessions.multi-workspace")
        // Use a dedicated Host ID so the scenario bridge's initial Ready
        // snapshot for "host-local" cannot race with the primed Cached fixture.
        val host = HostRef(InstanceId("local"), HostId("host-primed"))
        val cachedSnapshot = com.whalerein.android.corebridge.SessionListSnapshot(
            revision = 1uL,
            hostId = host.hostId.value,
            displayState = com.whalerein.android.corebridge.SessionListDisplayState.CONTENT,
            error = null,
            rows = emptyList(),
            workspaces = emptyList(),
            agents = emptyList(),
            isMultiAgent = false,
            agentFilter = null,
            cwdFilter = null,
            showingCached = true,
            complete = false,
            hasMore = false,
            loadingMore = false,
            query = "",
            showsArchived = false,
            archivedCount = 0u,
            emptyReason = null,
            suggestedCreateCwd = "",
            createAgentId = null,
            createCwd = null,
            createCwdExplicitDefault = false,
            agentChips = emptyList(),
            projectSections = emptyList(),
            recentWorkspaces = emptyList(),
            connectionPresentation =
                com.whalerein.android.corebridge.SessionConnectionPresentation.Connecting,
        )
        var loadDispatches = 0
        bridge.dispatchBefore = { action ->
            if (action is AppAction.LoadSessions) {
                loadDispatches += 1
            }
        }
        val feed = SessionListFeedImpl(bridge) { cachedSnapshot }
        try {
            feed.open(host)
            kotlinx.coroutines.delay(150)
            assertEquals(SessionListStatus.Cached, feed.state.value.status)
            assertEquals(0, loadDispatches)
        } finally {
            feed.close()
            bridge.close()
        }
    }
}
