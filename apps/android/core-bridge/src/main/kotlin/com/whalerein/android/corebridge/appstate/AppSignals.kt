// Process-level platform signals forwarded to the one AppController.
//
// A cold start is one foreground transition and one network attach; a resume
// is a later foreground transition and a network regain. The decision logic
// lives here (not in the Android callback) so it is JVM-testable, and the
// platform glue only translates framework callbacks into these methods.

package com.whalerein.android.corebridge.appstate

import com.whalerein.android.corebridge.AppAction

/**
 * The Core intents a process-level platform signal can request.
 *
 * Implemented over the single [AppControllerBridge]; a dependency graph without
 * Core (the Debug fixture graph) supplies a no-op sink.
 */
interface AppSignalSink {
    /** The process moved from background to foreground. */
    fun foreground()

    /** The platform network path came back after being lost. */
    fun networkRestored()
}

/**
 * Dispatch [AppAction.Resume] / [AppAction.NetworkRestored] on the one shared
 * controller.
 *
 * Dispatch is detached: platform callbacks run on the main thread while the
 * UniFFI call blocks. [owner] is a provider rather than a captured bridge so a
 * profile switch, which replaces the bridge behind the facade, keeps the same
 * sink valid.
 */
class AppLifecycleSignals internal constructor(
    private val dispatch: (AppAction) -> Unit,
) : AppSignalSink {
    override fun foreground() {
        dispatch(AppAction.Resume)
    }

    override fun networkRestored() {
        dispatch(AppAction.NetworkRestored)
    }

    companion object {
        fun forController(owner: () -> AppControllerBridge): AppLifecycleSignals =
            AppLifecycleSignals { action ->
                // A closed handle must not crash a lifecycle callback.
                runCatching { owner().dispatchDetached(action) }
            }
    }
}

/**
 * Decide one foreground transition.
 *
 * A process starts in the foreground, so the gate starts foreground: the
 * `ON_START` of the cold launch reports `false` and does not dispatch `Resume`
 * (the cold start is `Bootstrap`'s job). Only a real background -> foreground
 * transition returns `true`, independent of when the graph binds its sink.
 */
internal class ForegroundTransitionGate {
    private var foreground = true

    @Synchronized
    fun onForeground(): Boolean {
        if (foreground) return false
        foreground = true
        return true
    }

    @Synchronized
    fun onBackground() {
        foreground = false
    }

    @Synchronized
    fun isForeground(): Boolean = foreground
}

/**
 * Decide one connectivity regain transition.
 *
 * A network reported at registration (the cold-start attach) is not a regain.
 * The gate reports `true` once only after every known network was lost or the
 * platform reported the path unavailable, so flapping and multi-transport
 * devices do not dispatch on every `onAvailable`.
 */
internal class ConnectivityRegainGate {
    private val available = mutableSetOf<Int>()
    private var lost = false

    @Synchronized
    fun onAvailable(handle: Int): Boolean {
        available += handle
        if (!lost) return false
        lost = false
        return true
    }

    @Synchronized
    fun onLost(handle: Int) {
        available -= handle
        if (available.isEmpty()) lost = true
    }

    @Synchronized
    fun onUnavailable() {
        available.clear()
        lost = true
    }

    @Synchronized
    fun isLost(): Boolean = lost
}

/**
 * Route process-level platform signals to the bound [AppSignalSink].
 *
 * The gates run before the sink check on purpose: a transition that happens
 * while the graph is still opening is consumed, so the first `ON_START` after
 * `Bootstrap` does not dispatch a duplicate `Resume` once the sink is bound.
 * The router is safe with no sink bound, after [bind] is cleared, and on a
 * signed-out profile (Core's `Resume`/`NetworkRestored` return without work).
 */
class AppSignalRouter {
    private val foreground = ForegroundTransitionGate()
    private val connectivity = ConnectivityRegainGate()

    @Volatile
    private var sink: AppSignalSink? = null

    /** Bind the graph's sink, or clear it when the graph is closing. */
    @Synchronized
    fun bind(sink: AppSignalSink?) {
        this.sink = sink
    }

    /** One `ON_START`; dispatches at most one `Resume` per transition. */
    fun onForeground() {
        if (foreground.onForeground()) {
            sink?.foreground()
        }
    }

    /** One process background transition; re-arms [onForeground]. */
    fun onBackground() {
        foreground.onBackground()
    }

    /** One `onAvailable` callback; dispatches only on a real regain. */
    fun onNetworkAvailable(handle: Int) {
        if (connectivity.onAvailable(handle)) {
            sink?.networkRestored()
        }
    }

    /** One `onLost` callback; only the last loss arms the next regain. */
    fun onNetworkLost(handle: Int) {
        connectivity.onLost(handle)
    }

    /** `onUnavailable` (registration timeout / no path) arms the next regain. */
    fun onNetworkUnavailable() {
        connectivity.onUnavailable()
    }
}
