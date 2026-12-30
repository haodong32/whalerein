package com.whalerein.android.corebridge

import android.content.Context
import com.whalerein.android.corebridge.appstate.AppControllerBridge
import com.whalerein.android.corebridge.appstate.AppLifecycleSignals
import com.whalerein.android.corebridge.appstate.AppSignalSink
import com.whalerein.android.corebridge.appstate.ConversationStateModel
import com.whalerein.android.corebridge.appstate.SessionListFeedImpl
import com.whalerein.android.corebridge.appstate.SessionCreateControllerImpl
import com.whalerein.android.corebridge.appstate.SessionForkControllerImpl
import com.whalerein.android.corebridge.appstate.SessionToolsStateModel
import com.whalerein.android.corebridge.diagnostics.CoreDiagnosticReceiver
import com.whalerein.android.corebridge.ports.AccountAdapter
import com.whalerein.android.corebridge.ports.AccessPorts
import com.whalerein.android.corebridge.ports.AccessRecordStore
import com.whalerein.android.corebridge.ports.AndroidNetworkTierSource
import com.whalerein.android.corebridge.ports.AttachmentAdapter
import com.whalerein.android.corebridge.ports.AttachmentAuthorizationAdapter
import com.whalerein.android.corebridge.ports.AttachmentCachingAdapter
import com.whalerein.android.corebridge.ports.AttachmentPorts
import com.whalerein.android.corebridge.ports.AttachmentStagingAdapter
import com.whalerein.android.corebridge.ports.CloudAuthAdapter
import com.whalerein.android.corebridge.ports.ConversationPorts
import com.whalerein.android.corebridge.ports.CoreFailureSummaryAdapter
import com.whalerein.android.corebridge.ports.DirectoryAdapter
import com.whalerein.android.corebridge.ports.DraftAdapter
import com.whalerein.android.corebridge.ports.ExternalEntryAdapter
import com.whalerein.android.corebridge.ports.OperationsAdapter
import com.whalerein.android.corebridge.ports.PairingAdapter
import com.whalerein.android.corebridge.ports.PendingInputAdapter
import com.whalerein.android.corebridge.ports.ProfileAdapter
import com.whalerein.android.corebridge.ports.SessionListAdapter
import com.whalerein.android.corebridge.ports.StartupAdapter
import com.whalerein.android.corebridge.ports.NetworkTierSource
import com.whalerein.android.corebridge.ports.SupportPorts
import com.whalerein.android.state.conversation.ConversationController
import com.whalerein.android.state.conversation.SessionListFeed
import com.whalerein.android.state.conversation.SessionCreateController
import com.whalerein.android.state.conversation.SessionForkController
import com.whalerein.android.state.conversation.SessionToolsController
import com.whalerein.android.corebridge.state.StateDiagnosticSinkAdapter
import com.whalerein.android.corebridge.AppConfigView
import com.whalerein.android.corebridge.InstanceInput
import com.whalerein.android.corebridge.MobileAppController
import com.whalerein.android.corebridge.appConfigBootstrap
import com.whalerein.android.corebridge.appConfigRead
import com.whalerein.android.corebridge.appConfigSaveInstance
import com.whalerein.android.corebridge.appConfigSetActive
import com.whalerein.android.state.core.CoreFailure
import com.whalerein.android.state.core.DiagnosticSink
import com.whalerein.android.state.core.InstanceId
import com.whalerein.android.state.core.Outcome
import java.io.File
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/** Immutable app/Core provenance for diagnostics and settings. */
data class CoreProvenanceView(
    val coreRevision: String,
    val coreVersion: String,
    val appVersion: String,
)

/**
 * One installed Core handle plus every `:state` port adapter the app composes.
 *
 * The facade owns exactly one active instance. Profile activation closes the
 * previous handle after the new app document commits, so a failed activation
 * leaves the previous handle usable. All blocking FFI work runs on
 * [dispatcher]; observation has one consumer and a generation fence.
 */
class AndroidCore private constructor(
    val context: Context,
    val appConfigPath: String,
    private val journalSink: DiagnosticSink?,
    private val appVersion: String,
    private val dispatcher: CoroutineDispatcher,
    initial: InstanceId,
) : AutoCloseable {
    @Volatile
    var activeInstance: InstanceId = initial
        private set

    private val lock = Any()
    @Volatile
    private var installed: CoreBridge = openBridge(initial)
    private val closed = AtomicBoolean(false)
    private var appStateBridge: AppControllerBridge? = null

    /** Non-secret pending-attempt and last-target records. */
    internal val accessStore: AccessRecordStore by lazy {
        AccessRecordStore.besideConfig(appConfigPath)
    }

    val accessPorts: AccessPorts by lazy {
        AccessPorts(
            cloudAuth = CloudAuthAdapter(this, accessStore),
            profiles = ProfileAdapter(this),
            directory = DirectoryAdapter(this),
            pairing = PairingAdapter(this),
            startup = StartupAdapter(this, accessStore),
            externalEntry = ExternalEntryAdapter(this),
        )
    }

    val conversationPorts: ConversationPorts by lazy {
        ConversationPorts(
            pendingInput = PendingInputAdapter(this),
            draft = DraftAdapter(this),
            sessionList = SessionListAdapter(this),
        )
    }

    val supportPorts: SupportPorts by lazy {
        SupportPorts(
            operations = OperationsAdapter(this),
            account = AccountAdapter(this),
            failureSummary = CoreFailureSummaryAdapter(this),
        )
    }

    /** OS-derived network tier reported to Core; injectable for bridge tests. */
    internal val networkTier: NetworkTierSource by lazy { AndroidNetworkTierSource(context) }

    val attachmentPorts: AttachmentPorts by lazy {
        AttachmentPorts(
            attachments = AttachmentAdapter(this),
            staging = AttachmentStagingAdapter(this),
            authorization = AttachmentAuthorizationAdapter(this),
            caching = AttachmentCachingAdapter(this, networkTier),
        )
    }

    /** Alias matching the composition-root naming used by the app shell. */

    /** Direct session-lifecycle accessor for `SessionListViewModel`. */
    val sessionList: com.whalerein.android.state.conversation.SessionListPort
        get() = conversationPorts.sessionList

    internal val processId: String = UUID.randomUUID().toString()

    val provenance: CoreProvenanceView
        get() = CoreProvenanceView(
            coreRevision = installed.coreRevision,
            coreVersion = CoreProvenance.coreVersion,
            appVersion = appVersion,
        )

    /**
     * The single AppController for the active Core handle.
     *
     * Creating it observes nothing; opening a conversation installs Core's one
     * active watch, so the legacy observation port must not also be watching
     * while this controller drives a conversation.
     */
    fun appController(): AppControllerBridge = synchronized(lock) {
        check(!closed.get()) { "AndroidCore is closed" }
        appStateBridge ?: AppControllerBridge.live(controller()).also { appStateBridge = it }
    }

    /** A fresh snapshot-driven conversation screen for the active handle. */
    fun conversationController(): ConversationController =
        ConversationStateModel(
            controller = appController(),
            drafts = conversationPorts.draft,
            attachmentCaching = attachmentPorts.caching,
        )

    /** A fresh snapshot-driven session inventory for the active handle. */
    fun sessionListFeed(): SessionListFeed = SessionListFeedImpl(appController())

    /**
     * Process foreground and connectivity intents for the one AppController.
     *
     * The sink resolves the current bridge per dispatch, so a profile switch
     * that replaces the handle never leaves the platform relay pointing at a
     * closed controller.
     */
    val lifecycleSignals: AppSignalSink
        get() = AppLifecycleSignals.forController { appController() }

    /** A fresh snapshot-driven session tools screen for the active handle. */
    fun sessionToolsController(): SessionToolsController =
        SessionToolsStateModel(appController())

    /** A fresh snapshot-driven session-creation flow for the active handle. */
    fun sessionCreateController(): SessionCreateController =
        SessionCreateControllerImpl(appController())

    /** A fresh snapshot-driven session-fork flow for the active handle. */
    fun sessionForkController(): SessionForkController =
        SessionForkControllerImpl(appController())

    private fun closeAppControllerLocked() {
        appStateBridge?.close()
        appStateBridge = null
    }

    /** Active application controller for the port adapters in this package. */
    internal fun controller(): MobileAppController {
        check(!closed.get()) { "AndroidCore is closed" }
        return installed.rawController
    }

    internal fun appConfig(): AppConfigView = appConfigRead(appConfigPath)

    /** The environment currently recorded for the active Cloud profile. */
    fun currentCloudEnvironment(): String =
        appConfig().instances.firstOrNull { it.id == activeInstance.value }?.environment
            ?: "production"

    /**
     * Debug-build profile switch. Persists the selected environment and, for
     * the local environment, the imported root bundle before the graph is
     * rebuilt. Release builds never expose this path.
     */
    suspend fun applyCloudEnvironment(
        environment: String,
        cloudCaPem: String?,
    ): Outcome<Unit> = withContext(Dispatchers.IO) {
        if (environment !in CLOUD_ENVIRONMENTS) {
            return@withContext Outcome.Failure(
                CoreFailure("invalid_environment", "Unsupported Cloud environment."),
            )
        }
        val document = try {
            appConfigRead(appConfigPath)
        } catch (_: Throwable) {
            return@withContext Outcome.Failure(
                CoreFailure("profile_unavailable", "The active profile could not be read."),
            )
        }
        val record = document.instances.firstOrNull { it.id == activeInstance.value }
            ?: return@withContext Outcome.Failure(
                CoreFailure("profile_missing", "The active profile no longer exists."),
            )
        if (record.service != "whalerein_cloud") {
            return@withContext Outcome.Failure(
                CoreFailure("not_cloud", "The active profile is not a Cloud profile."),
            )
        }
        val ca = if (environment == "local") {
            cloudCaPem
                ?: record.cloudCaPath?.let { path ->
                    File(path).takeIf(File::isFile)?.readText()
                }
        } else {
            null
        }
        try {
            appConfigSaveInstance(
                appConfigPath,
                InstanceInput(
                    id = record.id,
                    service = "whalerein_cloud",
                    environment = environment,
                    dataDir = "instances/${record.id}/data",
                    standaloneCaPem = null,
                    cloudCaPem = ca,
                ),
            )
            Outcome.Success(Unit)
        } catch (error: Throwable) {
            Outcome.Failure(
                CoreFailure(
                    "environment_update_failed",
                    error.message?.takeIf { it.isNotBlank() } ?: "The environment could not be updated.",
                ),
            )
        }
    }

    /**
     * Reopen the active instance after its persisted configuration changed,
     * for example when a Standalone CA was just applied. A failure leaves the
     * previous, still-valid handle in place.
     */
    internal fun reloadActive(instance: InstanceId) {
        synchronized(lock) {
            if (closed.get()) return
            val next = openBridge(instance)
            val previous = installed
            installed = next
            activeInstance = instance
            closeAppControllerLocked()
            previous.close()
        }
    }

    /** Commit-then-swap profile activation. */
    internal fun switchTo(instance: InstanceId) {
        if (instance == activeInstance) return
        synchronized(lock) {
            if (closed.get()) return
            val next = openBridge(instance)
            val previous = installed
            installed = next
            activeInstance = instance
            closeAppControllerLocked()
            previous.close()
        }
    }

    private fun openBridge(instance: InstanceId): CoreBridge {
        var document = try {
            appConfigRead(appConfigPath)
        } catch (_: Throwable) {
            appConfigBootstrap(appConfigPath)
        }
        var view = document.instances.firstOrNull { it.id == instance.value }
            ?: document.instances.firstOrNull { it.id == document.app.activeInstanceId }
            ?: throw IllegalArgumentException("no such profile instance")
        if (!File(view.configPath).isFile) {
            // Bootstrap records entries but only materializes the active one.
            // Selecting the requested profile creates its validated TOML
            // before Core opens, and keeps a failed write from changing state.
            document = appConfigSetActive(appConfigPath, view.id)
            view = document.instances.firstOrNull { it.id == instance.value } ?: view
        }
        val receiver = journalSink?.let { sink ->
            CoreDiagnosticReceiver { event ->
                StateDiagnosticSinkAdapter(sink).onEvent(event)
            }
        }
        // Core validates data_dir and rejects unknown entries in it. Secrets
        // live beside the materialized instance document, never inside Core's
        // data_dir, so the Keystore store can be created before Core opens.
        val instanceRoot = File(view.configPath).parentFile
            ?: File(view.dataDir)
        return CoreBridge.open(
            context = context,
            configPath = view.configPath,
            instanceDirectory = instanceRoot,
            diagnosticReceiver = receiver,
        )
    }

    override fun close() {
        if (!closed.compareAndSet(false, true)) return
        synchronized(lock) {
            closeAppControllerLocked()
            installed.close()
        }
    }

    companion object {
        private val CLOUD_ENVIRONMENTS = setOf("production", "staging", "local")
        /**
         * Open the composition root.
         *
         * [appConfigPath] is the application's authoritative document; [instance]
         * selects the starting profile. [journalSink] receives Core's redacted
         * events through the existing `:state` diagnostic port.
         */
        fun open(
            context: Context,
            appConfigPath: String,
            instance: InstanceId,
            journalSink: DiagnosticSink? = null,
            appVersion: String = CoreProvenance.appVersion,
            dispatcher: CoroutineDispatcher = Dispatchers.IO,
        ): AndroidCore {
            try {
                appConfigRead(appConfigPath)
            } catch (_: Throwable) {
                appConfigBootstrap(appConfigPath)
            }
            return AndroidCore(context, appConfigPath, journalSink, appVersion, dispatcher, instance)
        }

        /**
         * Open the profile the app document records as active.
         *
         * [fallback] is used when the document is missing, unreadable or names
         * an instance it no longer lists, so a corrupt document still boots the
         * default Cloud profile instead of failing at startup.
         */
        fun openActive(
            context: Context,
            appConfigPath: String,
            fallback: InstanceId,
            journalSink: DiagnosticSink? = null,
            appVersion: String = CoreProvenance.appVersion,
            dispatcher: CoroutineDispatcher = Dispatchers.IO,
        ): AndroidCore = open(
            context = context,
            appConfigPath = appConfigPath,
            instance = resolvePersistedActiveInstance(appConfigPath, fallback),
            journalSink = journalSink,
            appVersion = appVersion,
            dispatcher = dispatcher,
        )
    }
}

/**
 * The app document's active profile, or [fallback] when it cannot be used.
 *
 * Reads without writing, so a missing or corrupt document does not itself
 * change the persisted selection.
 */
internal fun resolvePersistedActiveInstance(
    appConfigPath: String,
    fallback: InstanceId,
): InstanceId {
    val document = try {
        appConfigRead(appConfigPath)
    } catch (_: Throwable) {
        return fallback
    }
    val active = document.app.activeInstanceId.trim()
    if (document.instances.none { it.id == active }) return fallback
    return InstanceId(active)
}
