package com.whalerein.android.corebridge

import com.whalerein.android.corebridge.diagnostics.CoreDiagnosticReceiver
import com.whalerein.android.corebridge.diagnostics.newDiagnosticContext
import com.whalerein.android.corebridge.secret.AndroidSecretStore
import com.whalerein.android.corebridge.secret.SecretStoreDiagnostics
import com.whalerein.android.corebridge.trust.AndroidTrustRoots
import java.io.File
import com.whalerein.android.corebridge.DiagnosticEventView
import com.whalerein.android.corebridge.MobileAppController

/**
 * Owns the installed application controller and the Android platform adapters.
 *
 * Screens consume the shared `AppController`; this handle exposes the raw
 * controller to the remaining adapters and owns its lifetime.
 */
class CoreBridge private constructor(
    private val controller: MobileAppController,
) : AutoCloseable {
    internal val rawController: MobileAppController get() = controller

    val coreRevision: String
        get() = com.whalerein.android.corebridge.coreRevision()

    val coreVersion: String
        get() = CoreProvenance.coreVersion

    val appVersion: String
        get() = CoreProvenance.appVersion

    override fun close() {
        controller.close()
    }

    companion object {
        /**
         * Prepare Android trust, build the per-instance Keystore store and open
         * the controller. The diagnostic context is reserved before configuration
         * loads so startup failures are observable; the receiver may be null when
         * the app has not enabled the journal.
         */
        fun open(
            configPath: String,
            instanceDirectory: File,
            diagnosticReceiver: CoreDiagnosticReceiver? = null,
        ): CoreBridge {
            val context = diagnosticReceiver?.let { newDiagnosticContext(it) }
            val secretDiagnostics = diagnosticReceiver?.let { receiver ->
                SecretStoreDiagnostics { code ->
                    receiver.onDiagnostic(
                        DiagnosticEventView(
                            timeUnixMillis(),
                            context?.traceId() ?: "",
                            "warn",
                            code,
                            emptyMap(),
                        ),
                    )
                }
            }
            // The platform store is unreadable from Rust on Android, so the
            // anchors travel to Core as data. A failed extraction degrades to
            // the portable public roots instead of blocking startup.
            val platformTrust = try {
                AndroidTrustRoots.platformPem()
            } catch (_: Exception) {
                diagnosticReceiver?.onDiagnostic(
                    DiagnosticEventView(
                        timeUnixMillis(),
                        context?.traceId() ?: "",
                        "warn",
                        "native_trust_roots_unavailable",
                        emptyMap(),
                    ),
                )
                null
            }
            val secrets = AndroidSecretStore.create(instanceDirectory, secretDiagnostics)
            val controller = MobileAppController.open(
                configPath,
                secrets,
                context,
                platformTrust,
            )
            return CoreBridge(controller)
        }

        private fun timeUnixMillis(): Long = System.currentTimeMillis()
    }
}