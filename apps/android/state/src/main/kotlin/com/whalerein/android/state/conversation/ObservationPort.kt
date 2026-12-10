package com.whalerein.android.state.conversation

/**
 * Why a foreground observation ended.
 *
 * The observation port and watch request types are only used by the legacy Kotlin
 * screen model and now live in test fixtures; the app-state bridge reports the
 * same reason through [ConversationUiState.watch].
 */
enum class WatchEndReason {
    Requested,
    Timeout,
    Quiescent,
    FirstVisibleOutput,
    DroppedEvents,
    ScopeChanged,
    Backgrounded,
    Failed,
}
