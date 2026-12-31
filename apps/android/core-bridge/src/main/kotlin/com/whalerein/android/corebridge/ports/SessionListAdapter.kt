package com.whalerein.android.corebridge.ports

import com.whalerein.android.corebridge.AndroidCore
import com.whalerein.android.state.conversation.CreateSessionInput
import com.whalerein.android.state.conversation.CreatedSession
import com.whalerein.android.state.conversation.ForkSessionInput
import com.whalerein.android.state.conversation.ForkedSession
import com.whalerein.android.state.conversation.SessionAgentChoice
import com.whalerein.android.state.conversation.SessionCapabilities
import com.whalerein.android.state.conversation.SessionDetails
import com.whalerein.android.state.conversation.SessionListFailureCodes
import com.whalerein.android.state.conversation.SessionListPort
import com.whalerein.android.state.conversation.SessionListSnapshot
import com.whalerein.android.state.conversation.SessionSummary
import com.whalerein.android.state.core.CoreFailure
import com.whalerein.android.state.core.HostRef
import com.whalerein.android.state.core.Outcome
import com.whalerein.android.state.core.SessionRef
import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.MutationStatus
import com.whalerein.android.corebridge.SessionCreateRequest
import com.whalerein.android.corebridge.AppSessionDetail
import com.whalerein.android.corebridge.SessionRow

/**
 * Session lifecycle adapter (AC-08) over the shared Rust application state.
 *
 * Every read is a `Load…` intent on the one `AppController` and the result is
 * projected from its immutable snapshot. Identity checks stay here because a
 * stale snapshot must never be rebound to another Host or session.
 */
internal class SessionListAdapter(private val owner: AndroidCore) : SessionListPort {
    private val controller get() = owner.appController()

    override suspend fun list(host: HostRef): Outcome<SessionListSnapshot> = suspendOutcome {
        requireHost(host)
        val bridge = controller
        // One refresh: `LoadSessions` already loads the page and the Agent
        // catalog concurrently and projects the cached rows before the network,
        // so the separate Agent and create-support probes only added serial
        // round trips to the same data.
        bridge.dispatch(AppAction.LoadSessions(host.hostId.value))
        val list = bridge.sessionListSnapshot()
            ?: throw CoreFailureException(notFound("The Host inventory is unavailable."))
        if (list.hostId != host.hostId.value) {
            throw ForeignResult(SessionListFailureCodes.FOREIGN_HOST)
        }
        val management = bridge.sessionManagementSnapshot()
        SessionListSnapshot(
            host = host,
            sessions = list.rows.map { it.toSummary() },
            cached = list.showingCached,
            capabilities = SessionCapabilities(
                // The inventory does not probe create support. Offer creation
                // when the Host has Agents (or an earlier probe already said
                // yes); Core rejects an unsupported create explicitly.
                canCreate = list.agents.isNotEmpty() || management?.canCreate == true,
                canFork = list.rows.any { it.canFork },
            ),
            agents = list.agents.map { SessionAgentChoice(it.agentId, it.name) },
        )
    }

    override suspend fun details(session: SessionRef): Outcome<SessionDetails> = suspendOutcome {
        val bridge = controller
        bridge.dispatch(AppAction.LoadSessionDetails(session.toAppSessionRef()))
        val management = bridge.sessionManagementSnapshot()
        val detail = management?.details
        if (detail == null) {
            throw CoreFailureException(
                management?.detailsError?.toStableCoreFailure()
                    ?: CoreFailure(SessionListFailureCodes.DETAILS_REQUIRED, "The session is unavailable."),
            )
        }
        if (detail.hostId != session.host.hostId.value ||
            detail.sessionId != session.sessionId.value
        ) {
            throw ForeignResult(SessionListFailureCodes.FOREIGN_SESSION)
        }
        detail.toDetails(session)
    }

    override suspend fun create(
        host: HostRef,
        input: CreateSessionInput,
    ): Outcome<CreatedSession> = suspendUnconfirmedOf {
        requireHost(host)
        val bridge = controller
        bridge.dispatch(
            AppAction.CreateSession(
                hostId = host.hostId.value,
                request = SessionCreateRequest(
                    cwd = input.workingDirectory,
                    workspaceId = input.workspace,
                    agentPreset = input.preset,
                    preferredSessionId = input.preferredSessionId?.value,
                    instanceId = null,
                ),
            ),
        )
        val create = bridge.sessionManagementSnapshot()?.create
            ?: throw CoreFailureException(CoreFailure("internal", "The create result is unavailable."))
        when (create.status) {
            MutationStatus.CONFIRMED -> {
                val sessionId = create.sessionId
                    ?: throw CoreFailureException(
                        CoreFailure(
                            SessionListFailureCodes.DETAILS_REQUIRED,
                            "The Host did not confirm a created session.",
                            retryable = true,
                        ),
                    )
                // The confirmed identity is the whole contract: `CreatedSession`
                // allows null details, and the caller opens the session by id.
                // Reading details here only added a serial round trip to every
                // create; the details still arrive through Core's projections.
                CreatedSession(
                    SessionRef(host, com.whalerein.android.state.core.SessionId(sessionId)),
                    details = null,
                )
            }

            MutationStatus.UNCERTAIN -> throw CoreFailureException(
                create.error?.toStableCoreFailure()
                    ?: CoreFailure("uncertain", "The create result is unconfirmed.", retryable = true),
            )

            MutationStatus.FAILED -> throw CoreFailureException(
                create.error?.toStableCoreFailure()
                    ?: CoreFailure("internal", "The session could not be created."),
            )

            MutationStatus.IDLE, MutationStatus.SUBMITTING ->
                throw CoreFailureException(
                    CoreFailure("internal", "The create did not complete.", retryable = true),
                )
        }
    }

    override suspend fun fork(
        session: SessionRef,
        input: ForkSessionInput,
    ): Outcome<ForkedSession> = suspendUnconfirmedOf {
        // A resolved turn id from session details selects the same latest-turn
        // fork; it is not a second wire field and must not be rejected.
        val bridge = controller
        bridge.dispatch(AppAction.ForkSessionAt(session.toAppSessionRef()))
        val fork = bridge.sessionManagementSnapshot()?.fork
            ?: throw CoreFailureException(CoreFailure("internal", "The fork result is unavailable."))
        when (fork.status) {
            MutationStatus.CONFIRMED -> {
                val childId = fork.childSessionId ?: throw CoreFailureException(
                    CoreFailure(
                        SessionListFailureCodes.NO_COMPLETED_TURN,
                        "The session has no completed turn to fork.",
                    ),
                )
                if (fork.parentSessionId != null &&
                    fork.parentSessionId != session.sessionId.value
                ) {
                    throw ForeignResult(SessionListFailureCodes.FOREIGN_SESSION)
                }
                val child = SessionRef(
                    session.host,
                    com.whalerein.android.state.core.SessionId(childId),
                )
                val detail = fork.child?.takeIf {
                    it.hostId == session.host.hostId.value && it.sessionId == childId
                } ?: runCatching {
                    bridge.dispatch(AppAction.LoadSessionDetails(child.toAppSessionRef()))
                    bridge.sessionManagementSnapshot()?.details?.takeIf {
                        it.hostId == session.host.hostId.value && it.sessionId == childId
                    }
                }.getOrNull()
                    ?: throw CoreFailureException(
                        fork.childError?.toStableCoreFailure()
                            ?: CoreFailure(
                                SessionListFailureCodes.DETAILS_REQUIRED,
                                "The forked session details could not be read.",
                            ),
                    )
                ForkedSession(
                    child = child,
                    details = detail.toDetails(child),
                    workingDirectoryAvailable =
                    fork.workingDirectory != null && fork.workingDirectoryError == null,
                )
            }

            MutationStatus.UNCERTAIN -> throw CoreFailureException(
                fork.error?.toStableCoreFailure()
                    ?: CoreFailure("uncertain", "The fork result is unconfirmed.", retryable = true),
            )

            MutationStatus.FAILED -> throw CoreFailureException(
                fork.error?.toStableCoreFailure()
                    ?: CoreFailure("internal", "The session could not be forked."),
            )

            MutationStatus.IDLE, MutationStatus.SUBMITTING ->
                throw CoreFailureException(
                    CoreFailure("internal", "The fork did not complete.", retryable = true),
                )
        }
    }

    private fun requireHost(host: HostRef) {
        // The shell projection is the one Host authority and `Bootstrap`
        // publishes its cache projection before the first snapshot, so this is
        // a pure read. A `RefreshShell` here would put the control plane back on
        // the paint path. The null check stays defensive: the snapshot is never
        // null, and before a load it simply has no Hosts.
        val paired = controller.shellSnapshot()?.hosts.orEmpty()
        if (paired.none { it.hostId == host.hostId.value }) {
            throw ForeignResult(SessionListFailureCodes.FOREIGN_HOST)
        }
    }
}

private fun SessionRow.toSummary(): SessionSummary = SessionSummary(
    sessionId = com.whalerein.android.state.core.SessionId(sessionId),
    title = title.ifEmpty { null },
    updatedAtMillis = updatedAtUnixMs,
    hasPendingInput = queuedPrompts > 0u,
    hasFailedSend = hasFailedSend,
)

private fun AppSessionDetail.toDetails(session: SessionRef): SessionDetails = SessionDetails(
    session = session,
    title = title.ifEmpty { null },
    workingDirectory = cwd.ifEmpty { null },
    workspace = null,
    preset = null,
    // The binding's fork is explicitly "latest completed turn". A non-blank
    // history cursor proves a committed turn exists, so Fork is enabled and the
    // resolved locator is accepted back by the latest-turn fork request.
    latestCompletedTurnId = latestCompletedTurn(historyCursor, blank),
    updatedAtMillis = updatedAtUnixMs,
    cached = false,
)

private fun notFound(message: String): CoreFailure =
    CoreFailure(SessionListFailureCodes.DETAILS_REQUIRED, message)

private class ForeignResult(code: String) : Exception(code)

private class CoreFailureException(val failure: CoreFailure) : Exception(failure.message)

internal fun Throwable.asCoreFailure(): CoreFailure = when (this) {
    is ForeignResult -> CoreFailure(message ?: SessionListFailureCodes.FOREIGN_HOST, "Foreign result.")
    is CoreFailureException -> failure
    else -> toCoreFailure()
}

/** Session details expose the latest committed history locator as fork target. */
private fun latestCompletedTurn(historyCursor: String, blank: Boolean): String? =
    if (blank) null else historyCursor.ifEmpty { null }
