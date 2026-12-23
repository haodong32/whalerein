// Process-level lifecycle and connectivity glue.
//
// This class only translates Android callbacks into [AppSignalRouter]; every
// transition decision (is this a real foreground return, is this a real network
// regain) lives in the router so it stays JVM-testable. One relay exists per
// process and is owned by the application graph.

package com.whalerein.android.platform

import android.app.Activity
import android.app.Application
import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.os.Bundle
import com.whalerein.android.corebridge.appstate.AppSignalRouter

/**
 * Feeds process foreground and network-availability transitions to Core.
 *
 * Registration happens once, before the graph opens, so the first cold-start
 * `ON_START` is consumed by the router's gate (Core's `Bootstrap` already covers
 * the cold start) and only a real background -> foreground transition asks Core
 * to resume. The network callback registers the same way: the currently
 * available network is not a regain.
 *
 * A single-Activity app still needs the started-Activity set because a
 * configuration change stops and recreates the Activity; stops that belong to a
 * configuration change are ignored and the destroyed instance is dropped from
 * the set, so the set still empties on a real background transition.
 */
internal class ProcessLifecycleRelay(
    context: Context,
    private val signals: AppSignalRouter,
) : Application.ActivityLifecycleCallbacks, AutoCloseable {
    private val application = context.applicationContext as Application
    private val connectivity: ConnectivityManager? =
        context.applicationContext.getSystemService(ConnectivityManager::class.java)
    private val started = mutableSetOf<Activity>()

    private val networkCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            signals.onNetworkAvailable(network.hashCode())
        }

        override fun onLost(network: Network) {
            signals.onNetworkLost(network.hashCode())
        }

        override fun onUnavailable() {
            signals.onNetworkUnavailable()
        }
    }

    private var attached = false

    /** Register the callbacks once for the process. */
    @Synchronized
    fun attach() {
        if (attached) return
        attached = true
        application.registerActivityLifecycleCallbacks(this)
        // The permission is declared in the manifest; a missing service or a
        // restricted runtime still leaves the foreground signal working.
        runCatching { connectivity?.registerDefaultNetworkCallback(networkCallback) }
    }

    @Synchronized
    override fun close() {
        if (!attached) return
        attached = false
        runCatching { application.unregisterActivityLifecycleCallbacks(this) }
        runCatching { connectivity?.unregisterNetworkCallback(networkCallback) }
        started.clear()
    }

    override fun onActivityStarted(activity: Activity) {
        started += activity
        signals.onForeground()
    }

    override fun onActivityStopped(activity: Activity) {
        // A configuration change stops the old instance while the new one is
        // being created; the process never left the foreground.
        if (activity.isChangingConfigurations) return
        started -= activity
        if (started.isEmpty()) {
            signals.onBackground()
        }
    }

    override fun onActivityDestroyed(activity: Activity) {
        // Drops a configuration-change instance that was stopped while ignored
        // above. The matching ON_STOP already decided the process state.
        started -= activity
    }

    override fun onActivityCreated(activity: Activity, savedInstanceState: Bundle?) = Unit

    override fun onActivityResumed(activity: Activity) = Unit

    override fun onActivityPaused(activity: Activity) = Unit

    override fun onActivitySaveInstanceState(activity: Activity, outState: Bundle) = Unit
}
