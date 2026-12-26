// Snapshot-driven session tools: model catalog/selection and the pending queue.

package com.whalerein.android.corebridge.appstate

import com.whalerein.android.state.conversation.ModelInfo
import com.whalerein.android.state.conversation.ModelsUiState
import com.whalerein.android.state.conversation.PendingQueueItem
import com.whalerein.android.state.conversation.QueueUiState
import com.whalerein.android.state.conversation.SessionToolsController
import com.whalerein.android.state.conversation.SessionToolsUiState
import com.whalerein.android.state.conversation.ToolsOperation
import com.whalerein.android.state.conversation.ToolsOperationState
import com.whalerein.android.state.core.SessionRef
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.ConversationSnapshot
import com.whalerein.android.corebridge.LoadStatus
import com.whalerein.android.corebridge.QueueItemAction
import com.whalerein.android.corebridge.SessionManagementSnapshot
import com.whalerein.android.corebridge.StoreSnapshot
import com.whalerein.android.corebridge.ports.toAppSessionRef
import com.whalerein.android.corebridge.ports.toCoreFailure
import com.whalerein.android.corebridge.ports.toGuard
import com.whalerein.android.corebridge.ports.toStableCoreFailure

class SessionToolsStateModel(
    private val controller: AppControllerBridge,
) : SessionToolsController {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
    private val _state = MutableStateFlow(SessionToolsUiState())
    override val state: StateFlow<SessionToolsUiState> = _state.asStateFlow()

    private var scoped: SessionRef? = null
    private var management: SessionManagementSnapshot? = null
    private var conversation: ConversationSnapshot? = null
    @Volatile
    private var operation: ToolsOperationState = ToolsOperationState.Idle
    private var editingItemId: String? = null
    private var editDraft: String = ""

    init {
        scope.launch {
            controller.snapshot.collect { snapshot ->
                when (snapshot) {
                    is StoreSnapshot.All -> {
                        management = snapshot.v1.sessionManagement
                        conversation = snapshot.v1.conversation
                    }
                    is StoreSnapshot.SessionManagement -> management = snapshot.v1
                    is StoreSnapshot.Conversation -> conversation = snapshot.v1
                    else -> Unit
                }
                render()
            }
        }
    }

    override fun open(session: SessionRef) {
        if (scoped == session) return
        scoped = session
        _state.value = SessionToolsUiState(session = session)
        render()
        scope.launch {
            try {
                controller.dispatchScoped(session.toAppSessionRef(), AppAction.LoadModelCatalog)
                controller.dispatch(AppAction.ReadSessionModel)
                controller.dispatchScoped(session.toAppSessionRef(), AppAction.RefreshQueue)
            } catch (error: Throwable) {
                operation = ToolsOperationState.Failed(
                    ToolsOperation.LoadModels,
                    error.toCoreFailure(),
                )
                renderOperation()
            }
            render()
        }
    }

    override fun refresh() {
        val session = scoped ?: return
        scope.launch {
            try {
                controller.dispatchScoped(session.toAppSessionRef(), AppAction.LoadModelCatalog)
                controller.dispatch(AppAction.ReadSessionModel)
                controller.dispatchScoped(session.toAppSessionRef(), AppAction.RefreshQueue)
            } catch (error: Throwable) {
                operation = ToolsOperationState.Failed(
                    ToolsOperation.LoadModels,
                    error.toCoreFailure(),
                )
                renderOperation()
            }
        }
    }

    override fun selectModel(modelId: String) {
        val choice = parseChoice(modelId) ?: return
        val session = scoped ?: return
        operation = ToolsOperationState.InFlight(ToolsOperation.SelectModel)
        renderOperation()
        scope.launch {
            try {
                controller.dispatchScoped(
                    session.toAppSessionRef(),
                    AppAction.SelectModelAt(
                        session = session.toAppSessionRef(),
                        provider = choice.provider,
                        model = choice.model,
                        effort = choice.effort,
                    ),
                )
                operation = ToolsOperationState.Applied(ToolsOperation.SelectModel)
            } catch (error: Throwable) {
                operation = ToolsOperationState.Failed(
                    ToolsOperation.SelectModel,
                    error.toCoreFailure(),
                )
            }
            renderOperation()
            render()
        }
    }

    override fun beginEdit(itemId: String) {
        val item = conversation?.queue?.items?.firstOrNull { it.itemId == itemId } ?: return
        editingItemId = itemId
        editDraft = item.text
        render()
    }

    override fun updateEditDraft(text: String) {
        editDraft = text
        render()
    }

    override fun saveEdit() {
        val itemId = editingItemId ?: return
        val text = editDraft
        editingItemId = null
        editDraft = ""
        mutate(ToolsOperation.EditQueue, itemId, QueueItemAction.EDIT, text)
    }

    override fun cancelEdit() {
        editingItemId = null
        editDraft = ""
        render()
    }

    override fun removeItem(itemId: String) {
        mutate(ToolsOperation.RemoveQueue, itemId, QueueItemAction.REMOVE, null)
    }

    override fun steerItem(itemId: String) {
        mutate(ToolsOperation.SteerQueue, itemId, QueueItemAction.PROMOTE, null)
    }

    override fun close() {
        scope.cancel()
    }

    private fun mutate(
        kind: ToolsOperation,
        itemId: String,
        action: QueueItemAction,
        text: String?,
    ) {
        val session = scoped ?: return
        operation = ToolsOperationState.InFlight(kind)
        renderOperation()
        scope.launch {
            try {
                controller.dispatchScoped(
                    session.toAppSessionRef(),
                    AppAction.QueueAction(itemId, action, text),
                )
                operation = ToolsOperationState.Applied(kind)
            } catch (error: Throwable) {
                operation = ToolsOperationState.Failed(kind, error.toCoreFailure())
            }
            renderOperation()
            render()
        }
    }

    private fun render() {
        val session = scoped ?: return
        val snapshot = management ?: return
        if (snapshot.session?.hostId != session.host.hostId.value ||
            snapshot.session?.sessionId != session.sessionId.value
        ) {
            return
        }
        val models = modelsState(snapshot)
        val queue = queueState(session)
        _state.value = SessionToolsUiState(
            session = session,
            models = models,
            queue = queue,
            operation = operation,
            editingItemId = editingItemId,
            editDraft = editDraft,
        )
    }

    private fun renderOperation() {
        _state.value = _state.value.copy(operation = operation)
    }

    private fun modelsState(snapshot: SessionManagementSnapshot): ModelsUiState {
        if (snapshot.catalogStatus == LoadStatus.LOADING) return ModelsUiState.Loading
        val error = snapshot.catalogError
        if (error != null) {
            return if (error.code.name == "UNSUPPORTED") {
                ModelsUiState.Unsupported
            } else {
                ModelsUiState.Unavailable(error.toStableCoreFailure())
            }
        }
        val picker = snapshot.picker ?: return ModelsUiState.Loading
        val current = picker.effective?.let { effective ->
            choiceId(effective.provider, effective.model, effective.effort)
        }
        // The existing Android UI renders one row per model/effort pair, so
        // expand Core's provider groups into that flat list here.
        val choices = picker.groups.flatMap { group ->
            group.models.flatMap { model ->
                if (model.efforts.isEmpty()) {
                    val id = choiceId(model.provider, model.model, null)
                    listOf(
                        ModelInfo(
                            modelId = id,
                            displayName = model.modelName,
                            current = id == current,
                        ),
                    )
                } else {
                    model.efforts.map { effort ->
                        val id = choiceId(model.provider, model.model, effort.id)
                        ModelInfo(
                            modelId = id,
                            displayName = "${model.modelName} · ${effort.name}",
                            current = id == current,
                        )
                    }
                }
            }
        }
        return ModelsUiState.Ready(choices, current, guard = null)
    }

    private fun queueState(session: SessionRef): QueueUiState {
        val conversation = conversation ?: return QueueUiState.Loading
        if (conversation.session?.hostId != session.host.hostId.value ||
            conversation.session?.sessionId != session.sessionId.value
        ) {
            return QueueUiState.Loading
        }
        val queue = conversation.queue ?: return QueueUiState.Unsupported
        return QueueUiState.Ready(
            queue.items.map { item ->
                PendingQueueItem(
                    itemId = item.itemId,
                    text = item.text,
                    guard = item.toGuard(),
                    steerable = item.actions.contains(QueueItemAction.PROMOTE),
                )
            },
        )
    }

    private data class Choice(val provider: String, val model: String, val effort: String?)

    private fun choiceId(provider: String, model: String, effort: String?): String =
        listOf(provider, model, effort.orEmpty()).joinToString("|")

    private fun parseChoice(id: String): Choice? {
        val parts = id.split("|")
        if (parts.size != 3 || parts[0].isEmpty() || parts[1].isEmpty()) return null
        return Choice(parts[0], parts[1], parts[2].ifEmpty { null })
    }
}
