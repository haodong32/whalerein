package com.whalerein.android.state.conversation

import com.whalerein.android.state.core.CoreFailure
import com.whalerein.android.state.core.SessionRef

/** Session tools state: model catalog/current/select and pending queue. */
data class SessionToolsUiState(
    val session: SessionRef? = null,
    val models: ModelsUiState = ModelsUiState.Loading,
    val queue: QueueUiState = QueueUiState.Loading,
    val operation: ToolsOperationState = ToolsOperationState.Idle,
    val editingItemId: String? = null,
    val editDraft: String = "",
)

sealed interface ModelsUiState {
    data object Loading : ModelsUiState

    data class Ready(
        val models: List<ModelInfo>,
        val currentModelId: String?,
        val guard: Guard? = null,
    ) : ModelsUiState

    data object Unsupported : ModelsUiState

    data class Unavailable(val failure: CoreFailure) : ModelsUiState
}

sealed interface QueueUiState {
    data object Loading : QueueUiState

    data class Ready(val items: List<PendingQueueItem>) : QueueUiState

    data object Unsupported : QueueUiState

    data class Unavailable(val failure: CoreFailure) : QueueUiState
}

enum class ToolsOperation {
    LoadModels,
    LoadQueue,
    SelectModel,
    EditQueue,
    RemoveQueue,
    SteerQueue,
}

/** Guard conflict, missing capability and unconfirmed are distinct states. */
sealed interface ToolsOperationState {
    data object Idle : ToolsOperationState

    data class InFlight(val operation: ToolsOperation) : ToolsOperationState

    data class Applied(val operation: ToolsOperation) : ToolsOperationState

    data class MissingCapability(val operation: ToolsOperation) : ToolsOperationState

    data class GuardConflict(
        val operation: ToolsOperation,
        val currentGuard: Guard? = null,
    ) : ToolsOperationState

    data class Unconfirmed(
        val operation: ToolsOperation,
        val failure: CoreFailure,
    ) : ToolsOperationState

    data class Failed(
        val operation: ToolsOperation,
        val failure: CoreFailure,
    ) : ToolsOperationState
}
