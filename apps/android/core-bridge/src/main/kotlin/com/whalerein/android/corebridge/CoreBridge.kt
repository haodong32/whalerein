package com.whalerein.android.corebridge

import android.content.Context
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
            context: Context,
            configPath: String,
            instanceDirectory: File,
            diagnosticReceiver: CoreDiagnosticReceiver? = null,
        ): CoreBridge {
            val diagnosticContext = diagnosticReceiver?.let { newDiagnosticContext(it) }
            val secretDiagnostics = diagnosticReceiver?.let { receiver ->
                SecretStoreDiagnostics { code ->
                    receiver.onDiagnostic(
                        DiagnosticEventView(
                            timeUnixMillis(),
                            diagnosticContext?.traceId() ?: "",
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
                        diagnosticContext?.traceId() ?: "",
                        "warn",
                        "native_trust_roots_unavailable",
                        emptyMap(),
                    ),
                )
                null
            }
            val secrets = AndroidSecretStore.create(instanceDirectory, secretDiagnostics)
            // Core owns the attachment cache: the shell supplies one absolute,
            // purgeable cache directory per instance (the instance directory
            // name is the profile id) and never touches the files inside it.
            val attachmentCacheDirectory =
                File(context.cacheDir, "WhaleRein/${instanceDirectory.name}/attachments")
                    .apply { mkdirs() }
                    .absolutePath
            val controller = MobileAppController.open(
                configPath,
                secrets,
                diagnosticContext,
                platformTrust,
                attachmentCacheDirectory,
            )
            return CoreBridge(controller)
        }

        private fun timeUnixMillis(): Long = System.currentTimeMillis()
    }
}