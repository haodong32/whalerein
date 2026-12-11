package com.whalerein.android.state.conversation

import com.whalerein.android.state.core.CoreFailure
import com.whalerein.android.state.core.HostRef
import kotlinx.coroutines.flow.StateFlow

/**
 * Read-only session inventory owned by the shared Rust state machine.
 *
 * The screen model still owns typed details/create/fork outcomes; only the
 * inventory, its cache indicator and its filter policy move to Rust.
 */
data class SessionListFeedState(
    val host: HostRef? = null,
    val status: SessionListStatus = SessionListStatus.Idle,
    val sessions: List<SessionSummary> = emptyList(),
    val cached: Boolean = false,
    val agents: List<SessionAgentChoice> = emptyList(),
    val failure: CoreFailure? = null,
)

interface SessionListFeed {
    val state: StateFlow<SessionListFeedState>

    fun open(host: HostRef)

    fun refresh()
}
