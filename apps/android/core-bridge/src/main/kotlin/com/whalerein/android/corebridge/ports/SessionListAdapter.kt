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
import com.whalerein.android.corebridge.AppError
import com.whalerein.android.corebridge.MutationStatus
import com.whalerein.android.corebridge.SessionCreateRequest
import com.whalerein.android.corebridge.AppSessionDetail
import com.whalerein.android.corebridge.SessionRef as AppSessionRef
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
        bridge.dispatch(AppAction.LoadSessionAgents(host.hostId.value))
        bridge.dispatch(AppAction.LoadSessionCreateSupport(host.hostId.value))
        bridge.dispatch(AppAction.LoadSessions(host.hostId.value))
        val list = bridge.sessionListSnapshot()
            ?: throw CoreFailureException(notFound("The Host inventory is unavailable."))
        if (list.hostId != host.hostId.value) {
            throw ForeignResult(SessionListFailureCodes.FOREIGN_HOST)
        }
        val management = bridge.sessionManagementSnapshot()
        val agents = if (management?.agentsHostId == host.hostId.value) {
            management.agents.map { SessionAgentChoice(it.agentId, it.name) }
        } else {
            emptyList()
        }
        SessionListSnapshot(
            host = host,
            sessions = list.rows.map { it.toSummary() },
            cached = list.showingCached,
            capabilities = SessionCapabilities(
                canCreate = management?.canCreate == true,
                canFork = list.rows.any { it.canFork },
            ),
            agents = agents,
        )
    }

    override suspend fun details(session: SessionRef): Outcome<SessionDetails> = suspendOutcome {
        val bridge = controller
        bridge.dispatch(AppAction.LoadSessionDetails(session.toAppRef()))
        val management = bridge.sessionManagementSnapshot()
        val detail = management?.details
        if (detail == null) {
            throw CoreFailureException(
                management?.detailsError.toFailure()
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
                val session = SessionRef(host, com.whalerein.android.state.core.SessionId(sessionId))
                // The Host confirmed this identity. A failed details read must
                // not discard it, otherwise a retry would create a second
                // session.
                val details = runCatching {
                    bridge.dispatch(AppAction.LoadSessionDetails(session.toAppRef()))
                    val detail = bridge.sessionManagementSnapshot()?.details
                    if (detail != null &&
                        detail.hostId == host.hostId.value &&
                        detail.sessionId == sessionId
                    ) {
                        detail.toDetails(session)
                    } else {
                        null
                    }
                }.getOrNull()
                CreatedSession(session, details)
            }

            MutationStatus.UNCERTAIN -> throw CoreFailureException(
                create.error.toFailure()
                    ?: CoreFailure("uncertain", "The create result is unconfirmed.", retryable = true),
            )

            MutationStatus.FAILED -> throw CoreFailureException(
                create.error.toFailure()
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
        bridge.dispatch(AppAction.ForkSessionAt(session.toAppRef()))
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
                    bridge.dispatch(AppAction.LoadSessionDetails(child.toAppRef()))
                    bridge.sessionManagementSnapshot()?.details?.takeIf {
                        it.hostId == session.host.hostId.value && it.sessionId == childId
                    }
                }.getOrNull()
                    ?: throw CoreFailureException(
                        fork.childError.toFailure()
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
                fork.error.toFailure()
                    ?: CoreFailure("uncertain", "The fork result is unconfirmed.", retryable = true),
            )

            MutationStatus.FAILED -> throw CoreFailureException(
                fork.error.toFailure()
                    ?: CoreFailure("internal", "The session could not be forked."),
            )

            MutationStatus.IDLE, MutationStatus.SUBMITTING ->
                throw CoreFailureException(
                    CoreFailure("internal", "The fork did not complete.", retryable = true),
                )
        }
    }

    private suspend fun requireHost(host: HostRef) {
        // The shell projection is the one Host authority. Refresh it so an
        // app-state shell that was not loaded yet cannot reject a valid Host.
        val bridge = controller
        bridge.dispatch(AppAction.RefreshShell)
        val paired = bridge.shellSnapshot()?.hosts.orEmpty()
        if (paired.none { it.hostId == host.hostId.value }) {
            throw ForeignResult(SessionListFailureCodes.FOREIGN_HOST)
        }
    }
}

private fun SessionRef.toAppRef(): AppSessionRef =
    AppSessionRef(host.hostId.value, sessionId.value)

private fun SessionRow.toSummary(): SessionSummary = SessionSummary(
    sessionId = com.whalerein.android.state.core.SessionId(sessionId),
    title = title.ifEmpty { null },
    updatedAtMillis = updatedAtUnixMs,
    hasPendingInput = queuedPrompts > 0u,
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

private fun AppError?.toFailure(): CoreFailure? = this?.let {
    CoreFailure(it.code.name.lowercase(), "", it.retryable)
}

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
