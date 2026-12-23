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
import com.whalerein.android.corebridge.ports.toCoreFailure
import com.whalerein.android.corebridge.ports.toStableCoreFailure

class SessionListFeedImpl internal constructor(
    private val controller: AppControllerBridge,
    private val readSnapshot: () -> AppSessionListSnapshot?,
) : SessionListFeed {
    constructor(controller: AppControllerBridge) : this(controller, { controller.sessionListSnapshot() })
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
        // `Bootstrap` primes the shared snapshot before the first frame. Paint
        // it synchronously instead of blanking the inventory behind a spinner
        // for one collector hop, and skip a duplicate `LoadSessions` when
        // Bootstrap's data branch already has a load in flight for this Host.
        val primed = readSnapshot()
            ?.takeIf { it.hostId == host.hostId.value }
        if (primed != null) {
            apply(primed)
        } else {
            _state.update { it.copy(host = host, status = SessionListStatus.Loading) }
        }
        val loadInFlight = primed != null &&
            primed.error == null &&
            (primed.displayState == SessionListDisplayState.LOADING || primed.showingCached)
        if (!loadInFlight) {
            load(host)
        }
    }

    override fun refresh() {
        val host = host ?: return
        _state.update { it.copy(status = SessionListStatus.Loading) }
        load(host)
    }

    private fun load(host: HostRef) {
        scope.launch {
            try {
                controller.dispatch(AppAction.LoadSessions(host.hostId.value))
            } catch (error: Throwable) {
                if (this@SessionListFeedImpl.host == host) {
                    _state.update {
                        it.copy(status = SessionListStatus.Failed, failure = error.toCoreFailure())
                    }
                }
            }
        }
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
                failure = snapshot.error?.toStableCoreFailure(),
            )
        }
    }
}
