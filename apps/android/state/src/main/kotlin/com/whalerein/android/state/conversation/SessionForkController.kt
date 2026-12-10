package com.whalerein.android.state.conversation

import com.whalerein.android.state.core.SessionRef
import kotlinx.coroutines.flow.StateFlow

/**
 * Fork of one explicit session at its latest completed turn, owned by the
 * shared Rust state machine. The screen keeps its typed outcome states.
 */
interface SessionForkController {
    val state: StateFlow<ForkSessionUiState>

    fun fork(session: SessionRef)

    fun reset()

    fun close()
}
