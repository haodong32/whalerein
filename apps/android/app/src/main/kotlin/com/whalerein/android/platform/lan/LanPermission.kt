package com.whalerein.android.platform.lan

import android.content.pm.PackageManager
import android.os.Build
import androidx.activity.ComponentActivity
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat
import com.whalerein.android.platform.ActivityResultWaiter
import com.whalerein.android.state.access.LanPermissionState
import com.whalerein.android.state.access.PairingPort
import com.whalerein.android.state.access.StandaloneTarget
import com.whalerein.android.state.access.TransportValidation
import com.whalerein.android.state.core.DiagnosticEvent
import com.whalerein.android.state.core.DiagnosticLevel
import com.whalerein.android.state.core.DiagnosticSink
import com.whalerein.android.state.core.InstanceId
import com.whalerein.android.state.core.Outcome
import java.net.InetAddress
import java.net.URI
import java.net.URISyntaxException
import java.net.UnknownHostException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/** Narrow seam so the graph stays independent of the hosting Activity. */
interface LanPermissionGateway {
    suspend fun state(): LanPermissionState

    suspend fun request(): LanPermissionState
}

/**
 * `ACCESS_LOCAL_NETWORK` for a Standalone target that resolves to a LAN address.
 *
 * The permission is not a shipping requirement on releases before it exists:
 * those return [LanPermissionState.NotRequired] and never show a prompt. Public
 * Cloud never constructs this path.
 */
class ActivityLanPermission(
    private val activity: ComponentActivity,
    private val diagnostics: DiagnosticSink,
) : LanPermissionGateway {
    private val pending = ActivityResultWaiter<LanPermissionState>()
    private var lastPermission: LanPermissionState = LanPermissionState.Unknown

    private val launcher: ActivityResultLauncher<String> =
        activity.registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
            lastPermission = if (granted) LanPermissionState.Granted else LanPermissionState.Denied
            emit(if (granted) "lan_permission_granted" else "lan_permission_denied")
            pending.complete(lastPermission)
        }

    override suspend fun state(): LanPermissionState = withContext(Dispatchers.Main.immediate) {
        if (!permissionExists()) return@withContext LanPermissionState.NotRequired
        if (ContextCompat.checkSelfPermission(activity, PERMISSION) == PackageManager.PERMISSION_GRANTED) {
            lastPermission = LanPermissionState.Granted
        } else if (lastPermission == LanPermissionState.Granted) {
            lastPermission = LanPermissionState.Revoked
        }
        lastPermission
    }

    override suspend fun request(): LanPermissionState = when (val current = state()) {
        LanPermissionState.NotRequired, LanPermissionState.Granted -> current
        else -> pending.launch { launcher.launch(PERMISSION) } ?: LanPermissionState.Unknown
    }

    private fun permissionExists(): Boolean = Build.VERSION.SDK_INT >= LOCAL_NETWORK_API

    private fun emit(event: String) {
        diagnostics.emit(
            DiagnosticEvent(
                level = DiagnosticLevel.Info,
                event = event,
                stage = "transport",
            ),
        )
    }

    private companion object {
        const val PERMISSION = "android.permission.ACCESS_LOCAL_NETWORK"
        const val LOCAL_NETWORK_API = 37
    }
}

/**
 * Pairing adapter seam that only surfaces LAN permission state for a target that
 * actually resolves to a local/private address.
 */
class LanAwarePairingPort(
    private val delegate: PairingPort,
    private val lan: LanPermissionGateway,
) : PairingPort by delegate {
    private var lanExpected: Boolean? = null

    override suspend fun validateTarget(
        instance: InstanceId,
        target: StandaloneTarget,
    ): Outcome<TransportValidation> {
        lanExpected = isPrivateTarget(target.url)
        return delegate.validateTarget(instance, target)
    }

    override suspend fun lanPermission(): LanPermissionState {
        if (lanExpected != true) return LanPermissionState.NotRequired
        return lan.state()
    }

    override suspend fun requestLanPermission(): LanPermissionState {
        if (lanExpected != true) return LanPermissionState.NotRequired
        return lan.request()
    }

    internal fun isPrivateTarget(url: String): Boolean {
        val host = try {
            URI(url).host?.lowercase()?.removeSurrounding("[", "]")
        } catch (_: URISyntaxException) {
            null
        } ?: return false

        if (host == "localhost" || host.endsWith(".local")) return true
        if (':' in host) {
            // URI has already validated the IPv6 literal. Strip the interface
            // scope since classification depends only on the address bytes.
            val address = try {
                InetAddress.getByName(host.substringBefore('%'))
            } catch (_: UnknownHostException) {
                return false
            }
            return address.isLoopbackAddress || address.isLinkLocalAddress || address.isSiteLocalAddress ||
                (address.address.size == 16 && (address.address[0].toInt() and 0xfe) == 0xfc)
        }
        val parts = host.split('.')
        if (parts.size != 4) return false
        val octets = parts.map { it.toIntOrNull()?.takeIf { octet -> octet in 0..255 } ?: return false }
        val (first, second) = octets
        return first == 127 || first == 10 ||
            (first == 172 && second in 16..31) ||
            (first == 192 && second == 168) ||
            (first == 169 && second == 254)
    }
}
