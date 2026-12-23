package com.whalerein.android.corebridge.appstate

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

/**
 * The dispatch decision for the process-level platform signals.
 *
 * The Android framework callbacks themselves are a one-line translation (see
 * `ProcessLifecycleRelay`); the decisions live in the router so they can be
 * exercised without a device.
 */
class AppSignalRouterTest {
    private class Recorder : AppSignalSink {
        val events = mutableListOf<String>()

        override fun foreground() {
            events += "resume"
        }

        override fun networkRestored() {
            events += "network-restored"
        }
    }

    @Test
    fun `cold start is consumed and a real background return resumes once`() {
        val sink = Recorder()
        val router = AppSignalRouter()
        router.bind(sink)

        // ON_START of the cold launch: `Bootstrap` owns this transition.
        router.onForeground()
        assertEquals(emptyList<String>(), sink.events)

        // A second Activity starting while the process is already foreground.
        router.onForeground()
        assertEquals(emptyList<String>(), sink.events)

        router.onBackground()
        router.onForeground()
        assertEquals(listOf("resume"), sink.events)

        // Repeated ON_START without an intervening background is not a transition.
        router.onForeground()
        assertEquals(listOf("resume"), sink.events)

        router.onBackground()
        router.onForeground()
        assertEquals(listOf("resume", "resume"), sink.events)
    }

    @Test
    fun `a foreground transition before the graph binds is not replayed later`() {
        val sink = Recorder()
        val router = AppSignalRouter()

        // The graph is still opening: the cold-start transition is consumed.
        router.onForeground()
        router.bind(sink)
        router.onForeground()
        assertEquals(emptyList<String>(), sink.events)

        router.onBackground()
        router.onForeground()
        assertEquals(listOf("resume"), sink.events)
    }

    @Test
    fun `a background transition while unbound does not resurrect a stale sink`() {
        val first = Recorder()
        val second = Recorder()
        val router = AppSignalRouter()
        router.bind(first)
        router.onBackground()
        router.bind(second)

        router.onForeground()
        assertEquals(listOf("resume"), second.events)
        assertEquals(emptyList<String>(), first.events)

        router.bind(null)
        router.onBackground()
        router.onForeground()
        assertEquals(listOf("resume"), second.events)
    }

    @Test
    fun `the network attached at registration is not a regain`() {
        val sink = Recorder()
        val router = AppSignalRouter()
        router.bind(sink)

        router.onNetworkAvailable(1)
        assertEquals(emptyList<String>(), sink.events)

        // A second transport arriving while one is still up is not a regain.
        router.onNetworkAvailable(2)
        assertEquals(emptyList<String>(), sink.events)
    }

    @Test
    fun `only the last network loss arms one regain`() {
        val sink = Recorder()
        val router = AppSignalRouter()
        router.bind(sink)
        router.onNetworkAvailable(1)
        router.onNetworkAvailable(2)

        // Losing one of two transports keeps the path up.
        router.onNetworkLost(1)
        router.onNetworkAvailable(1)
        assertEquals(emptyList<String>(), sink.events)

        router.onNetworkLost(1)
        router.onNetworkLost(2)
        router.onNetworkAvailable(2)
        assertEquals(listOf("network-restored"), sink.events)

        // The regain is one-shot until the next total loss.
        router.onNetworkAvailable(1)
        assertEquals(listOf("network-restored"), sink.events)

        router.onNetworkLost(1)
        router.onNetworkLost(2)
        router.onNetworkAvailable(1)
        assertEquals(listOf("network-restored", "network-restored"), sink.events)
    }

    @Test
    fun `an unavailable path arms the next regain`() {
        val sink = Recorder()
        val router = AppSignalRouter()
        router.bind(sink)

        router.onNetworkAvailable(1)
        router.onNetworkUnavailable()
        router.onNetworkAvailable(1)
        assertEquals(listOf("network-restored"), sink.events)
    }

    @Test
    fun `without a bound sink transitions are consumed but never dispatched`() {
        val router = AppSignalRouter()
        router.onNetworkLost(1)
        router.onNetworkAvailable(1)
        router.onForeground()
        router.onBackground()
        router.onForeground()

        val sink = Recorder()
        router.bind(sink)
        // Still foreground and still online: no pending transition is replayed.
        router.onForeground()
        router.onNetworkAvailable(1)
        assertEquals(emptyList<String>(), sink.events)

        router.onBackground()
        router.onNetworkLost(1)
        router.onForeground()
        router.onNetworkAvailable(1)
        assertEquals(listOf("resume", "network-restored"), sink.events)
    }

    @Test
    fun `gates track their own state for diagnostics`() {
        val foreground = ForegroundTransitionGate()
        assertFalse(foreground.onForeground())
        assertTrue(foreground.isForeground())
        foreground.onBackground()
        assertTrue(foreground.onForeground())
        assertTrue(foreground.isForeground())

        val connectivity = ConnectivityRegainGate()
        assertFalse(connectivity.onAvailable(7))
        assertFalse(connectivity.isLost())
        connectivity.onLost(7)
        assertTrue(connectivity.isLost())
        assertTrue(connectivity.onAvailable(7))
    }
}
