package com.whalerein.android

import com.whalerein.android.state.access.CloudAuthPort
import com.whalerein.android.state.access.DirectoryPort
import com.whalerein.android.state.access.ExternalEntryPort
import com.whalerein.android.state.access.PairingPort
import com.whalerein.android.state.access.ProfilePort
import com.whalerein.android.state.access.StartupPort
import com.whalerein.android.corebridge.appstate.AppSignalSink
import com.whalerein.android.state.attachments.AttachmentAuthorizationPort
import com.whalerein.android.state.attachments.AttachmentPort
import com.whalerein.android.state.attachments.AttachmentStaging
import com.whalerein.android.state.attachments.DestinationWriter
import com.whalerein.android.state.conversation.ConversationController
import com.whalerein.android.state.conversation.DraftPort
import com.whalerein.android.state.conversation.PendingInputPort
import com.whalerein.android.state.conversation.SessionListFeed
import com.whalerein.android.state.conversation.SessionListPort
import com.whalerein.android.state.conversation.SessionCreateController
import com.whalerein.android.state.conversation.SessionForkController
import com.whalerein.android.state.conversation.SessionToolsController
import com.whalerein.android.state.core.Clock
import com.whalerein.android.state.core.DiagnosticSink
import com.whalerein.android.state.core.IdGenerator
import com.whalerein.android.state.core.InstanceId
import com.whalerein.android.state.support.AccountPort
import com.whalerein.android.state.support.CoreFailureSummaryPort
import com.whalerein.android.state.support.Journal
import com.whalerein.android.state.support.JournalExporter
import com.whalerein.android.state.support.OperationsPort

/**
 * Composition-root contract for the whole app.
 *
 * Every property is a `:state` port or a shared `:state` type. Screens are
 * constructed only from this interface, so instrumentation fixtures can build a
 * deterministic fake graph without Core, Android Keystore or the native bridge.
 *
 * Production is supplied by [BridgeAppDependencies], which wraps the
 * `:core-bridge` facade. `:app` never imports generated UniFFI types or JNA.
 */
interface AppDependencies : AutoCloseable {
    // Access: six typed ports.
    val cloudAuth: CloudAuthPort
    val profiles: ProfilePort
    val directory: DirectoryPort
    val pairing: PairingPort
    val startup: StartupPort
    val externalEntry: ExternalEntryPort

    // Conversation: pending input, drafts, inventory and the shared controller.
    // Observation, history, composer, wait, command and queue reads are no
    // longer separate ports: the shared Rust controller owns them.
    val pendingInput: PendingInputPort
    val drafts: DraftPort
    val sessionList: SessionListPort

    /**
     * The snapshot-driven conversation screen for the active Core handle.
     *
     * Every platform graph provides one; a fixture that does not build the
     * native bridge supplies an in-memory controller instead of a second
     * Kotlin policy layer.
     */
    fun conversationController(): ConversationController

    /** Snapshot-driven session inventory, when the graph provides one. */
    fun sessionListFeed(): SessionListFeed? = null

    /**
     * Process foreground and connectivity intents for the single Core
     * controller. A graph without Core (the Debug fixture graph) returns a
     * no-op sink.
     */
    fun lifecycleSignals(): AppSignalSink = NoopAppSignals

    /** Snapshot-driven model/queue tools for the active Core handle. */
    fun sessionToolsController(): SessionToolsController

    /** Snapshot-driven session creation, when the graph provides one. */
    fun sessionCreateController(): SessionCreateController? = null

    /** Snapshot-driven session fork, when the graph provides one. */
    fun sessionForkController(): SessionForkController? = null

    // Support: operations, account, the scoped journal and optional Core summary.
    val operations: OperationsPort
    val account: AccountPort
    val journal: Journal
    val journalExporter: JournalExporter
    val coreFailureSummary: CoreFailureSummaryPort?

    // Attachments: transfer, private staging, authorization and the picker writer.
    val attachments: AttachmentPort
    val attachmentStaging: AttachmentStaging
    val attachmentAuthorization: AttachmentAuthorizationPort
    val destinationWriter: DestinationWriter

    // Shared infrastructure and provenance.
    val clock: Clock
    val ids: IdGenerator
    val diagnosticSink: DiagnosticSink
    val coreVersion: String
    val appVersion: String

    /** The Core instance this graph is currently bound to. */
    val instance: InstanceId
}

/** A graph without Core accepts process signals and does nothing with them. */
private object NoopAppSignals : AppSignalSink {
    override fun foreground() = Unit

    override fun networkRestored() = Unit
}
