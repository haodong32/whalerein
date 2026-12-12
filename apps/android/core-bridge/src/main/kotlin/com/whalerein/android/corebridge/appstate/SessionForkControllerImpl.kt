// Session fork over the shared Rust state machine.

package com.whalerein.android.corebridge.appstate

import com.whalerein.android.state.conversation.ForkSessionUiState
import com.whalerein.android.state.conversation.SessionForkController
import com.whalerein.android.state.core.CoreFailure
import com.whalerein.android.state.core.HostId
import com.whalerein.android.state.core.HostRef
import com.whalerein.android.state.core.InstanceId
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
import com.whalerein.android.corebridge.SessionRef as AppSessionRef
import com.whalerein.android.corebridge.StoreSnapshot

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
                val management = when (snapshot) {
                    is StoreSnapshot.All -> snapshot.v1.sessionManagement
                    is StoreSnapshot.SessionManagement -> snapshot.v1
                    else -> return@collect
                }
                val parent = target ?: return@collect
                if (management.revision <= minRevision) return@collect
                if (management.session?.hostId != parent.host.hostId.value ||
                    management.session?.sessionId != parent.sessionId.value
                ) {
                    return@collect
                }
                val fork = management.fork
                _state.value = when (fork.status) {
                    MutationStatus.IDLE -> ForkSessionUiState.Idle
                    MutationStatus.SUBMITTING -> ForkSessionUiState.InFlight
                    MutationStatus.CONFIRMED -> fork.childSessionId?.let { child ->
                        ForkSessionUiState.Forked(
                            child = SessionRef(parent.host, SessionId(child)),
                            workingDirectoryAvailable = fork.workingDirectory != null,
                        )
                    } ?: ForkSessionUiState.Failed(failure(fork.error))
                    MutationStatus.UNCERTAIN ->
                        ForkSessionUiState.Unconfirmed(failure(fork.error))
                    MutationStatus.FAILED ->
                        if (fork.error?.code?.name == "UNSUPPORTED") {
                            ForkSessionUiState.Unsupported
                        } else {
                            ForkSessionUiState.Failed(failure(fork.error))
                        }
                }
            }
        }
    }

    override fun fork(session: SessionRef) {
        minRevision = currentManagementRevision()
        target = session
        _state.value = ForkSessionUiState.InFlight
        scope.launch {
            controller.dispatch(
                AppAction.ForkSessionAt(
                    AppSessionRef(session.host.hostId.value, session.sessionId.value),
                ),
            )
        }
    }

    override fun reset() {
        target = null
        minRevision = currentManagementRevision()
        _state.value = ForkSessionUiState.Idle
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
