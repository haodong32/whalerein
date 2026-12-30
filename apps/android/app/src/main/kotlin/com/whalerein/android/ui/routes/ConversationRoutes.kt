package com.whalerein.android.ui.routes

import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.getValue
import androidx.compose.ui.Modifier
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewmodel.compose.viewModel
import androidx.lifecycle.viewmodel.initializer
import androidx.lifecycle.viewmodel.viewModelFactory
import com.whalerein.android.AppDependencies
import com.whalerein.android.state.conversation.ConversationController
import com.whalerein.android.state.conversation.ConversationFocusDispatch
import com.whalerein.android.state.conversation.PendingEntryUiState
import com.whalerein.android.state.conversation.dispatchConversationFocus
import com.whalerein.android.state.conversation.PendingInputViewModel
import com.whalerein.android.state.core.SessionRef
import com.whalerein.android.state.conversation.SessionToolsController
import com.whalerein.android.ui.conversation.ConversationScreen
import com.whalerein.android.ui.conversation.PendingInputSheet
import com.whalerein.android.ui.conversation.SessionToolsScreen

@Composable
fun ConversationRoute(
    dependencies: AppDependencies,
    session: SessionRef,
    focusItemId: String?,
    openPendingSheet: Boolean,
    onBack: () -> Unit,
    onOpenTools: () -> Unit,
    onSaveAttachment: (String) -> Unit,
) {
    // Production and fixtures both drive one shared conversation controller;
    // the Compose tree renders its state and forwards intents only.
    val holder: ConversationHolder = viewModel(
        factory = viewModelFactory {
            initializer { ConversationHolder(dependencies.conversationController()) }
        },
    )
    val controller = holder.controller
    val pending: PendingInputViewModel = viewModel(
        factory = viewModelFactory {
            initializer {
                PendingInputViewModel(
                    port = dependencies.pendingInput,
                    clock = dependencies.clock,
                    ids = dependencies.ids,
                    diagnostics = dependencies.diagnosticSink,
                )
            }
        },
    )
    val state by controller.state.collectAsStateWithLifecycle()
    val pendingState by pending.state.collectAsStateWithLifecycle()
    val listState = rememberLazyListState()
    var sheetRequested by remember { mutableStateOf(false) }

    LaunchedEffect(session) {
        controller.open(session)
        pending.open(session)
        // Record the authorized target for the next cold launch. This is the
        // only place a conversation becomes the user's last destination.
        dependencies.startup.recordTarget(session)
    }
    ObserveForeground(
        onVisible = { controller.open(session) },
        onHidden = controller::detach,
    )
    LaunchedEffect(focusItemId) {
        if (focusItemId != null) pending.openItem(focusItemId)
    }
    // A focus id may name a committed message rather than pending input. Resolve
    // the pending lookup first; only a proven miss triggers the exact reread.
    LaunchedEffect(focusItemId, pendingState.focusedItemId, pendingState.detail) {
        when (
            val dispatch = dispatchConversationFocus(
                focusItemId,
                pendingState.focusedItemId,
                pendingState.detail,
            )
        ) {
            is ConversationFocusDispatch.ExactMessage -> {
                pending.dismissSheet()
                controller.loadExact(dispatch.messageId)
            }

            ConversationFocusDispatch.PendingInput,
            ConversationFocusDispatch.None,
            -> Unit
        }
    }
    LaunchedEffect(openPendingSheet) {
        if (openPendingSheet) sheetRequested = true
    }
    LaunchedEffect(sheetRequested, pendingState.entry, pendingState.focusedItemId) {
        if (!sheetRequested) return@LaunchedEffect
        if (pendingState.focusedItemId != null) return@LaunchedEffect
        val items = (pendingState.entry as? PendingEntryUiState.Current)?.items ?: return@LaunchedEffect
        val first = items.firstOrNull() ?: return@LaunchedEffect
        pending.openItem(first.itemId)
    }

    ConversationScreen(
        state = state,
        listState = listState,
        onBack = onBack,
        onOpenTools = onOpenTools,
        onOpenPendingInput = {
            sheetRequested = true
            pending.open(session)
        },
        onLoadOlder = controller::loadOlder,
        onLoadCached = controller::loadCached,
        onRetryHistory = controller::loadOlder,
        onDraftChange = controller::updateDraft,
        onSelectMode = controller::selectDeliveryMode,
        onSelectFollowMode = controller::selectFollowMode,
        onSubmit = controller::submit,
        onStop = controller::stop,
        onWait = controller::waitForQuiescence,
        onCancelWait = controller::cancelWait,
        onRecoverSend = controller::recoverSend,
        onRetryContentRead = controller::retryContentRead,
        onConsumeAnnouncement = controller::consumeAnnouncement,
        onSaveAttachment = onSaveAttachment,
        onEnsureAttachment = controller::ensureAttachmentCached,
        onCancelAttachmentDownload = controller::cancelAttachmentDownload,
        onCancelQueuedAuto = controller::cancelQueuedAutoAttachment,
        modifier = Modifier.fillMaxSize(),
    )

    PendingInputSheet(
        state = pendingState,
        onDismiss = {
            sheetRequested = false
            pending.dismissSheet()
        },
        onApprove = pending::approve,
        onReject = pending::reject,
        onToggleOption = { questionId, optionId ->
            val current = pendingState.answers[questionId]
            val selected = current?.selectedOptionIds.orEmpty().toMutableSet()
            if (!selected.add(optionId)) selected.remove(optionId)
            pending.setAnswer(questionId, selected.toList(), current?.text.orEmpty())
        },
        onAnswerText = { questionId, text ->
            val current = pendingState.answers[questionId]
            pending.setAnswer(questionId, current?.selectedOptionIds.orEmpty(), text)
        },
        onSubmitAnswers = pending::submitAnswers,
        onCancelAnswer = pending::cancelAnswer,
    )
}

@Composable
fun SessionToolsRoute(
    dependencies: AppDependencies,
    session: SessionRef,
    onBack: () -> Unit,
) {
    val holder: SessionToolsHolder = viewModel(
        factory = viewModelFactory {
            initializer { SessionToolsHolder(dependencies.sessionToolsController()) }
        },
    )
    val controller = holder.controller
    val state by controller.state.collectAsStateWithLifecycle()
    LaunchedEffect(session) { controller.open(session) }
    SessionToolsScreen(
        state = state,
        onBack = onBack,
        onSelectModel = controller::selectModel,
        onBeginEdit = controller::beginEdit,
        onEditDraftChange = controller::updateEditDraft,
        onSaveEdit = controller::saveEdit,
        onCancelEdit = controller::cancelEdit,
        onRemoveItem = controller::removeItem,
        onSteerItem = controller::steerItem,
        modifier = Modifier.fillMaxSize(),
    )
}

private class SessionToolsHolder(
    val controller: SessionToolsController,
) : ViewModel() {
    override fun onCleared() {
        controller.close()
    }
}

@Composable
private fun ObserveForeground(
    onVisible: () -> Unit,
    onHidden: () -> Unit,
) {
    val lifecycleOwner = LocalLifecycleOwner.current
    val currentOnVisible by rememberUpdatedState(onVisible)
    val currentOnHidden by rememberUpdatedState(onHidden)
    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_START -> currentOnVisible()
                Lifecycle.Event.ON_STOP -> currentOnHidden()
                else -> Unit
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
            // Leaving the composition (background or another destination) must
            // release the scoped watch; reopening is idempotent in the model.
            currentOnHidden()
        }
    }
}

/**
 * Survives configuration changes for the snapshot-backed conversation screen.
 * The controller (and Core's single watch) is released only when the screen's
 * ViewModel store is cleared, never on a rotation.
 */
private class ConversationHolder(
    val controller: ConversationController,
) : ViewModel() {
    override fun onCleared() {
        controller.close()
    }
}
