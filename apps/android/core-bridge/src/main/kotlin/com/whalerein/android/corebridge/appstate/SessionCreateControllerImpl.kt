// Session creation over the shared Rust state machine.

package com.whalerein.android.corebridge.appstate

import com.whalerein.android.state.conversation.CreateSessionUiState
import com.whalerein.android.state.conversation.SessionCreateController
import com.whalerein.android.state.conversation.CreateSessionInput
import com.whalerein.android.state.core.CoreFailure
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
import com.whalerein.android.corebridge.MutationStatus
import com.whalerein.android.corebridge.SessionCreateRequest
import com.whalerein.android.corebridge.StoreSnapshot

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
                val management = when (snapshot) {
                    is StoreSnapshot.All -> snapshot.v1.sessionManagement
                    is StoreSnapshot.SessionManagement -> snapshot.v1
                    else -> return@collect
                }
                val scoped = host ?: return@collect
                if (management.revision <= minRevision) return@collect
                if (management.hostId != scoped.hostId.value) return@collect
                val create = management.create
                _state.value = when (create.status) {
                    MutationStatus.IDLE -> CreateSessionUiState.Idle
                    MutationStatus.SUBMITTING -> CreateSessionUiState.InFlight
                    MutationStatus.CONFIRMED -> create.sessionId?.let { id ->
                        CreateSessionUiState.Created(SessionRef(scoped, SessionId(id)))
                    } ?: CreateSessionUiState.Failed(failure(create.error))
                    MutationStatus.UNCERTAIN ->
                        CreateSessionUiState.Unconfirmed(failure(create.error))
                    MutationStatus.FAILED ->
                        if (create.error?.code?.name == "UNSUPPORTED") {
                            CreateSessionUiState.Unsupported
                        } else {
                            CreateSessionUiState.Failed(failure(create.error))
                        }
                }
            }
        }
    }

    override fun create(host: HostRef, input: CreateSessionInput) {
        this.minRevision = currentManagementRevision()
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
        }
    }

    override fun reset() {
        host = null
        minRevision = currentManagementRevision()
        _state.value = CreateSessionUiState.Idle
    }

    private fun currentManagementRevision(): ULong = when (val snap = controller.snapshot.value) {
        is StoreSnapshot.All -> snap.v1.sessionManagement.revision
        is StoreSnapshot.SessionManagement -> snap.v1.revision
        else -> 0uL
    }

    override fun close() {
        scope.cancel()
    }

    private fun failure(error: com.whalerein.android.corebridge.AppError?): CoreFailure =
        CoreFailure(error?.code?.name?.lowercase() ?: "internal", "", error?.retryable ?: false)
}
