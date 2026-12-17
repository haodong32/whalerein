// Session inventory over the shared Rust state machine.
//
// The screen keeps details/create/fork outcomes local; the list itself, its
// cache indicator and the archived/query projection come from
// `SessionListSnapshot`.

package com.whalerein.android.corebridge.appstate

import com.whalerein.android.state.conversation.SessionListFeed
import com.whalerein.android.state.conversation.SessionListFeedState
import com.whalerein.android.state.conversation.SessionListStatus
import com.whalerein.android.state.conversation.SessionSummary
import com.whalerein.android.state.core.CoreFailure
import com.whalerein.android.state.core.HostRef
import com.whalerein.android.state.core.SessionId
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.SessionListDisplayState
import com.whalerein.android.corebridge.SessionListSnapshot as AppSessionListSnapshot
import com.whalerein.android.corebridge.StoreSnapshot

class SessionListFeedImpl(
    private val controller: AppControllerBridge,
) : SessionListFeed {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
    private val _state = MutableStateFlow(SessionListFeedState())
    override val state: StateFlow<SessionListFeedState> = _state.asStateFlow()
    private var host: HostRef? = null

    init {
        scope.launch {
            controller.snapshot.collect { snapshot ->
                when (snapshot) {
                    is StoreSnapshot.All -> apply(snapshot.v1.sessionList)
                    is StoreSnapshot.SessionList -> apply(snapshot.v1)
                    else -> Unit
                }
            }
        }
    }

    override fun open(host: HostRef) {
        this.host = host
        _state.update { it.copy(host = host, status = SessionListStatus.Loading) }
        scope.launch {
            controller.dispatch(AppAction.LoadSessions(host.hostId.value))
        }
    }

    override fun refresh() {
        val host = host ?: return
        _state.update { it.copy(status = SessionListStatus.Loading) }
        scope.launch { controller.dispatch(AppAction.LoadSessions(host.hostId.value)) }
    }

    fun close() {
        scope.cancel()
    }

    private fun apply(snapshot: AppSessionListSnapshot) {
        val scoped = host ?: return
        if (snapshot.hostId != scoped.hostId.value) return
        _state.update {
            SessionListFeedState(
                host = scoped,
                status = when (snapshot.displayState) {
                    SessionListDisplayState.LOADING -> SessionListStatus.Loading
                    SessionListDisplayState.CONTENT -> if (snapshot.showingCached) {
                        SessionListStatus.Cached
                    } else {
                        SessionListStatus.Ready
                    }
                    SessionListDisplayState.EMPTY -> SessionListStatus.Ready
                    SessionListDisplayState.FAILED -> SessionListStatus.Failed
                },
                sessions = snapshot.rows.map { row ->
                    SessionSummary(
                        sessionId = SessionId(row.sessionId),
                        title = row.title.takeIf { it.isNotBlank() },
                        updatedAtMillis = row.updatedAtUnixMs,
                        hasPendingInput = row.queuedPrompts > 0u,
                    )
                },
                cached = snapshot.showingCached,
                failure = snapshot.error?.let { error ->
                    CoreFailure(error.code.name.lowercase(), "", retryable = error.retryable)
                },
            )
        }
    }
}
