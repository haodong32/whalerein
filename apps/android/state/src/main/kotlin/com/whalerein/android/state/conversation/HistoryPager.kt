package com.whalerein.android.state.conversation

import com.whalerein.android.state.core.CoreFailure

/**
 * Paged committed-history status shown by the conversation screen.
 *
 * The state machine that builds it from history page values is only used by the
 * legacy Kotlin screen model and now lives in test fixtures.
 */
enum class HistoryInvalidReason {
    Expired,
    Replaced,
    ProjectionMismatch,
    ForeignSession,
    ExactMissing,
}

sealed interface HistoryPagerStatus {
    data object Idle : HistoryPagerStatus

    data object LoadingLatest : HistoryPagerStatus

    data object LoadingOlder : HistoryPagerStatus

    data class Ready(val atEnd: Boolean) : HistoryPagerStatus

    /** Eligible offline cache; [available] is false for a known-empty cache. */
    data class Cached(val atEnd: Boolean, val available: Boolean = true) : HistoryPagerStatus

    data class CachedUnavailable(val failure: CoreFailure) : HistoryPagerStatus

    data class Invalidated(val reason: HistoryInvalidReason) : HistoryPagerStatus

    data class Failed(val failure: CoreFailure) : HistoryPagerStatus
}
