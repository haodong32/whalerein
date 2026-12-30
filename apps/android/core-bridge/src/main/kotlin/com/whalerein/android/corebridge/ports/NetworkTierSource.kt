package com.whalerein.android.corebridge.ports

import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import com.whalerein.android.corebridge.NetworkTier

/**
 * The OS-derived network budget the shell reports to Core.
 *
 * This is an OS capability, not policy: Core owns the byte thresholds, the queue
 * and the manual bypass that consume the tier.
 */
fun interface NetworkTierSource {
    fun current(): NetworkTier
}

/**
 * [`ConnectivityManager`]-backed [NetworkTierSource].
 *
 * An unmetered, internet-capable active network is `UNCONSTRAINED`; a metered
 * network, a captive/validating network or no active network at all is
 * `CONSTRAINED`, so Core never assumes a cheap path it cannot verify.
 */
internal class AndroidNetworkTierSource(context: Context) : NetworkTierSource {
    private val connectivity =
        context.applicationContext.getSystemService(ConnectivityManager::class.java)

    override fun current(): NetworkTier {
        val manager = connectivity ?: return NetworkTier.CONSTRAINED
        val network = manager.activeNetwork ?: return NetworkTier.CONSTRAINED
        val capabilities = manager.getNetworkCapabilities(network)
            ?: return NetworkTier.CONSTRAINED
        val connected = capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) &&
            capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)
        return networkTierFor(connected = connected, metered = manager.isActiveNetworkMetered)
    }
}

/**
 * Pure mapping from one connectivity snapshot to Core's tier.
 *
 * Kept separate from [`ConnectivityManager`] so JVM tests can cover it without
 * an Android runtime.
 */
internal fun networkTierFor(connected: Boolean, metered: Boolean): NetworkTier =
    if (connected && !metered) NetworkTier.UNCONSTRAINED else NetworkTier.CONSTRAINED
