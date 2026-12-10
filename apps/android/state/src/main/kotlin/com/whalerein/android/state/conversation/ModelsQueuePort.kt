package com.whalerein.android.state.conversation

/** Display metadata for one selectable model. */
data class ModelInfo(
    val modelId: String,
    val displayName: String,
    val current: Boolean = false,
)

/** One pending queued item; [guard] scopes its mutation. */
data class PendingQueueItem(
    val itemId: String,
    val text: String,
    val guard: Guard,
    val steerable: Boolean = true,
)
