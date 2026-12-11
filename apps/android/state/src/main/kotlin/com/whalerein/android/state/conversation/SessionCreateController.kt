package com.whalerein.android.state.conversation

import com.whalerein.android.state.core.HostRef
import kotlinx.coroutines.flow.StateFlow

/**
 * Host-scoped session creation owned by the shared Rust state machine.
 *
 * The typed outcome stays [CreateSessionUiState] so the screen keeps its
 * unconfirmed/unsupported distinctions.
 */
interface SessionCreateController {
    val state: StateFlow<CreateSessionUiState>

    fun create(host: HostRef, input: CreateSessionInput)

    fun reset()

    fun close()
}
