package com.whalerein.android.state.conversation

import com.whalerein.android.state.core.SessionRef
import kotlinx.coroutines.flow.StateFlow

/**
 * Session tools screen contract: model catalog/selection and pending queue.
 *
 * `:core-bridge` implements it over `SessionManagementSnapshot` and
 * `ConversationSnapshot.queue`; the Rust store owns catalog fingerprinting,
 * effective effort and queue capabilities.
 */
interface SessionToolsController {
    val state: StateFlow<SessionToolsUiState>

    fun open(session: SessionRef)
    fun refresh()
    fun selectModel(modelId: String)
    fun beginEdit(itemId: String)
    fun updateEditDraft(text: String)
    fun saveEdit()
    fun cancelEdit()
    fun removeItem(itemId: String)
    fun steerItem(itemId: String)
    fun close()
}
