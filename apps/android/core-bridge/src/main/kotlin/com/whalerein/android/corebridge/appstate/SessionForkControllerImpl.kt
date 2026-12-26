// Session fork over the shared Rust state machine.

package com.whalerein.android.corebridge.appstate

import com.whalerein.android.state.conversation.ForkSessionUiState
import com.whalerein.android.state.conversation.SessionForkController
import com.whalerein.android.state.core.SessionId
import com.whalerein.android.state.core.SessionRef
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.SessionManagementSnapshot
import com.whalerein.android.corebridge.SessionRef as AppSessionRef

class SessionForkControllerImpl(
    private val controller: AppControllerBridge,
) : SessionForkController {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
    private val _state = MutableStateFlow<ForkSessionUiState>(ForkSessionUiState.Idle)
    override val state: StateFlow<ForkSessionUiState> = _state.asStateFlow()
    @Volatile
    private var target: SessionRef? = null
    @Volatile
    private var minRevision: ULong = 0uL

    init {
        scope.launch {
            controller.snapshot.collect { snapshot ->
                val management = ManagementMutationProjection.managementFor(
                    snapshot,
                    minRevision,
                ) ?: return@collect
                applyManagement(management)
            }
        }
    }

    private fun applyManagement(management: SessionManagementSnapshot) {
        val parent = target ?: return
        if (management.revision <= minRevision) return
        // Fork is a mutation with its own result and does not rebind
        // the inspected management scope. Attribute the result by its
        // parent session when Core provides one instead of requiring
        // management.session to equal the fork target.
        val fork = management.fork
        if (fork.parentSessionId != null &&
            fork.parentSessionId != parent.sessionId.value
        ) {
            return
        }
        val outcome = ManagementMutationProjection.project(
            management = management,
            kind = "fork",
            hostId = parent.host.hostId.value,
            status = fork.status,
            slotSessionId = fork.childSessionId,
            error = fork.error,
        )
        _state.value = when (outcome) {
            ManagementMutationOutcome.Idle -> ForkSessionUiState.Idle
            ManagementMutationOutcome.Submitting -> ForkSessionUiState.InFlight
            is ManagementMutationOutcome.Confirmed -> ForkSessionUiState.Forked(
                child = SessionRef(parent.host, SessionId(outcome.sessionId)),
                workingDirectoryAvailable = !outcome.retained &&
                    fork.workingDirectory != null,
            )
            is ManagementMutationOutcome.Unconfirmed ->
                ForkSessionUiState.Unconfirmed(outcome.failure)
            ManagementMutationOutcome.Unsupported -> ForkSessionUiState.Unsupported
            is ManagementMutationOutcome.Failed ->
                ForkSessionUiState.Failed(outcome.failure)
        }
    }

    override fun fork(session: SessionRef) {
        minRevision = controller.sessionManagementSnapshot()?.revision
            ?: ManagementMutationProjection.currentRevision(controller.snapshot.value)
        target = session
        _state.value = ForkSessionUiState.InFlight
        scope.launch {
            controller.dispatch(
                AppAction.ForkSessionAt(
                    AppSessionRef(session.host.hostId.value, session.sessionId.value),
                ),
            )
            // ForkSessionAt publishes both SessionManagement and SessionList;
            // MutableStateFlow conflation can drop the SessionManagement
            // emission before the collector runs, so read the settled snapshot.
            controller.sessionManagementSnapshot()?.let(::applyManagement)
        }
    }

    override fun reset() {
        target = null
        minRevision = controller.sessionManagementSnapshot()?.revision
            ?: ManagementMutationProjection.currentRevision(controller.snapshot.value)
        _state.value = ForkSessionUiState.Idle
    }

    override fun close() {
        scope.cancel()
    }
}
