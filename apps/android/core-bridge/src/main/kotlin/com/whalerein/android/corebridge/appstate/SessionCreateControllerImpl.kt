// Session creation over the shared Rust state machine.

package com.whalerein.android.corebridge.appstate

import com.whalerein.android.state.conversation.CreateSessionUiState
import com.whalerein.android.state.conversation.SessionCreateController
import com.whalerein.android.state.conversation.CreateSessionInput
import com.whalerein.android.state.core.HostRef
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
import com.whalerein.android.corebridge.SessionCreateRequest
import com.whalerein.android.corebridge.SessionManagementSnapshot

class SessionCreateControllerImpl(
    private val controller: AppControllerBridge,
) : SessionCreateController {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
    private val _state = MutableStateFlow<CreateSessionUiState>(CreateSessionUiState.Idle)
    override val state: StateFlow<CreateSessionUiState> = _state.asStateFlow()
    @Volatile
    private var host: HostRef? = null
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
        val scoped = host ?: return
        if (management.revision <= minRevision) return
        // Create no longer rebinds the inspected management scope; the
        // result is identified by the single create slot (a newer
        // operation replaces it), matching the fork contract. The
        // revision gate above keeps older snapshots from re-emitting a
        // previous result, so the Host check is unnecessary here.
        val create = management.create
        val outcome = ManagementMutationProjection.project(
            management = management,
            kind = "create",
            hostId = scoped.hostId.value,
            status = create.status,
            slotSessionId = create.sessionId,
            error = create.error,
        )
        _state.value = when (outcome) {
            ManagementMutationOutcome.Idle -> CreateSessionUiState.Idle
            ManagementMutationOutcome.Submitting -> CreateSessionUiState.InFlight
            is ManagementMutationOutcome.Confirmed -> CreateSessionUiState.Created(
                SessionRef(scoped, SessionId(outcome.sessionId)),
            )
            is ManagementMutationOutcome.Unconfirmed ->
                CreateSessionUiState.Unconfirmed(outcome.failure)
            ManagementMutationOutcome.Unsupported -> CreateSessionUiState.Unsupported
            is ManagementMutationOutcome.Failed ->
                CreateSessionUiState.Failed(outcome.failure)
        }
    }

    override fun create(host: HostRef, input: CreateSessionInput) {
        this.minRevision = controller.sessionManagementSnapshot()?.revision
            ?: ManagementMutationProjection.currentRevision(controller.snapshot.value)
        this.host = host
        _state.value = CreateSessionUiState.InFlight
        scope.launch {
            controller.dispatch(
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
            // CreateSession publishes both SessionManagement and SessionList;
            // MutableStateFlow conflation can drop the SessionManagement
            // emission before the collector runs, so read the settled snapshot.
            controller.sessionManagementSnapshot()?.let(::applyManagement)
        }
    }

    override fun reset() {
        host = null
        minRevision = controller.sessionManagementSnapshot()?.revision
            ?: ManagementMutationProjection.currentRevision(controller.snapshot.value)
        _state.value = CreateSessionUiState.Idle
    }

    override fun close() {
        scope.cancel()
    }
}
