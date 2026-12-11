package com.whalerein.android.state.conversation

import com.whalerein.android.state.core.SessionRef

/**
 * Pure conversation projection state. Preview blocks are ordered independently
 * from committed messages; committed identity is the only merge key.
 *
 * The shared state machine produces this state through the app-state bridge, and
 * the render projection consumes it. The event reducer that used to build it
 * from the legacy Kotlin ports now lives in test fixtures only.
 */
data class ConversationState(
    val scope: SessionRef? = null,
    val generation: Long = 0,
    val committed: List<Message> = emptyList(),
    val previews: List<PreviewBlock> = emptyList(),
    val toolActivities: List<ToolActivity> = emptyList(),
    val pendingItems: List<PendingItem> = emptyList(),
    val phase: RunPhase = RunPhase.Unknown,
    /** True while a committed Attempt end is still waiting for its message. */
    val syncing: Boolean = false,
    val endedAttempts: Set<String> = emptySet(),
    val nextOrder: Long = 0,
) {
    companion object {
        fun begin(scope: SessionRef, generation: Long): ConversationState =
            ConversationState(scope = scope, generation = generation)
    }
}