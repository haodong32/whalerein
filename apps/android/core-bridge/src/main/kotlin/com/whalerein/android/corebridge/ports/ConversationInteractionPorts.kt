package com.whalerein.android.corebridge.ports

import com.whalerein.android.corebridge.AndroidCore
import com.whalerein.android.corebridge.BridgeFailure
import com.whalerein.android.corebridge.appstate.AppControllerBridge
import com.whalerein.android.state.conversation.AnswerRef
import com.whalerein.android.state.conversation.ConversationFailureCodes
import com.whalerein.android.state.conversation.ApprovalDecision
import com.whalerein.android.state.conversation.DraftPort
import com.whalerein.android.state.conversation.Guard
import com.whalerein.android.state.conversation.PendingActionOutcome
import com.whalerein.android.state.conversation.PendingApproval
import com.whalerein.android.state.conversation.PendingDetailResult
import com.whalerein.android.state.conversation.PendingInputPort
import com.whalerein.android.state.conversation.PendingItem
import com.whalerein.android.state.conversation.PendingListResult
import com.whalerein.android.state.conversation.PendingSendRecord
import com.whalerein.android.state.conversation.Question
import com.whalerein.android.state.conversation.QuestionAnswer
import com.whalerein.android.state.conversation.QuestionBatch
import com.whalerein.android.state.conversation.QuestionKind
import com.whalerein.android.state.conversation.QuestionOption
import com.whalerein.android.state.core.CoreFailure
import com.whalerein.android.state.core.Outcome
import com.whalerein.android.state.core.SessionRef
import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.AppCommandStatus
import com.whalerein.android.corebridge.AppQuestionBatchView
import com.whalerein.android.corebridge.ApprovalItem
import com.whalerein.android.corebridge.ConversationSnapshot
import com.whalerein.android.corebridge.QuestionAnswerInput
import com.whalerein.android.corebridge.SessionRef as AppSessionRef
import kotlinx.serialization.json.Json
import com.whalerein.android.corebridge.StoreSnapshot

/**
 * Approvals and questions projected from the shared conversation snapshot.
 *
 * Every read is an `OpenConversation` intent (or the already-open snapshot for
 * the same scope) and every decision dispatches the matching `AppAction`. The
 * reviewed guard is revalidated against the current snapshot; the Rust state
 * machine still owns the authoritative Host submission.
 */
internal class PendingInputAdapter(private val owner: AndroidCore) : PendingInputPort {
    private fun appSession(scope: SessionRef) =
        AppSessionRef(scope.host.hostId.value, scope.sessionId.value)

    private suspend fun openAndRead(scope: SessionRef): ConversationSnapshot {
        val bridge = owner.appController()
        val current = bridge.conversationSnapshot()
        if (current?.session?.hostId == scope.host.hostId.value &&
            current.session?.sessionId == scope.sessionId.value
        ) {
            return current
        }
        bridge.dispatch(AppAction.OpenConversation(appSession(scope)))
        return bridge.conversationSnapshot()
            ?: throw BridgeFailure.Unavailable("The conversation is unavailable.")
    }

    override suspend fun list(scope: SessionRef): PendingListResult = try {
        val conversation = openAndRead(scope)
        val items = buildList {
            conversation.approvals
                .filter { it.state.isPendingApproval() }
                .forEach { add(it.toPendingItem()) }
            conversation.questions.batches.forEach { add(it.toPendingItem()) }
        }
        PendingListResult.Current(items)
    } catch (error: Throwable) {
        pendingListAfterQuestionFailure(emptyList(), error.toCoreFailure())
    }

    override suspend fun get(scope: SessionRef, itemId: String): PendingDetailResult = try {
        val conversation = openAndRead(scope)
        conversation.approvals.firstOrNull { it.approvalId == itemId }?.let {
            PendingDetailResult.Found(it.toPendingItem())
        } ?: conversation.questions.batches.firstOrNull { it.batchId == itemId }?.let {
            PendingDetailResult.Found(it.toPendingItem())
        } ?: PendingDetailResult.Missing
    } catch (error: Throwable) {
        val failure = error.toCoreFailure()
        if (failure.code == "not_found") PendingDetailResult.Missing
        else PendingDetailResult.Unavailable(failure)
    }

    override suspend fun resolveApproval(
        scope: SessionRef,
        approvalId: String,
        decision: ApprovalDecision,
        guard: Guard,
    ): PendingActionOutcome = try {
        val conversation = openAndRead(scope)
        val approval = conversation.approvals.firstOrNull { it.approvalId == approvalId }
            ?: return PendingActionOutcome.ResolvedElsewhere
        if (guard != approval.guard()) {
            return PendingActionOutcome.GuardChanged(approval.guard())
        }
        if (!approval.state.isPendingApproval()) {
            return PendingActionOutcome.ResolvedElsewhere
        }
        val bridge = owner.appController()
        bridge.dispatch(
            if (decision == ApprovalDecision.Approve) {
                AppAction.Approve(approvalId)
            } else {
                AppAction.Reject(approvalId)
            },
        )
        when (bridge.conversationSnapshot()?.command?.status) {
            AppCommandStatus.SETTLED, AppCommandStatus.ACCEPTED ->
                PendingActionOutcome.Applied(approvalId)

            AppCommandStatus.UNCERTAIN -> PendingActionOutcome.Unconfirmed(
                CoreFailure("uncertain", "The decision result is unknown.", retryable = true),
            )

            AppCommandStatus.REJECTED -> PendingActionOutcome.Failed(
                CoreFailure("rejected", "The decision was rejected."),
            )

            else -> PendingActionOutcome.Unconfirmed(
                CoreFailure("uncertain", "The decision result is unknown.", retryable = true),
            )
        }
    } catch (error: Throwable) {
        val failure = error.toCoreFailure()
        when (failure.code) {
            "conflict", "stale_catalog" -> PendingActionOutcome.GuardChanged(null)
            "not_found" -> PendingActionOutcome.ResolvedElsewhere
            "unsupported_capability", "unsupported" -> PendingActionOutcome.Unsupported
            else -> if (failure.retryable) PendingActionOutcome.Unconfirmed(failure)
            else PendingActionOutcome.Failed(failure)
        }
    }

    override suspend fun answerQuestion(
        scope: SessionRef,
        batchId: String,
        answers: List<QuestionAnswer>,
        guard: Guard,
        answerRef: AnswerRef,
    ): PendingActionOutcome = try {
        val conversation = openAndRead(scope)
        val batch = conversation.questions.batches.firstOrNull { it.batchId == batchId }
            ?: return PendingActionOutcome.ResolvedElsewhere
        if (guard != batch.guard()) {
            return PendingActionOutcome.GuardChanged(batch.guard())
        }
        if (!batch.answerable) {
            return PendingActionOutcome.ResolvedElsewhere
        }
        val inputs = answers.map { answer ->
            QuestionAnswerInput(
                id = answer.questionId,
                selected = answer.selectedOptionIds,
                custom = answer.text,
            )
        }
        val bridge = owner.appController()
        bridge.dispatch(AppAction.AnswerQuestions(batchId, inputs))
        when (bridge.conversationSnapshot()?.command?.status) {
            AppCommandStatus.SETTLED, AppCommandStatus.ACCEPTED ->
                PendingActionOutcome.Applied(batchId)

            AppCommandStatus.UNCERTAIN -> PendingActionOutcome.Unconfirmed(
                CoreFailure("uncertain", "The answer result is unknown.", retryable = true),
            )

            AppCommandStatus.REJECTED -> PendingActionOutcome.Failed(
                CoreFailure("rejected", "The answer was rejected."),
            )

            else -> PendingActionOutcome.Unconfirmed(
                CoreFailure("uncertain", "The answer result is unknown.", retryable = true),
            )
        }
    } catch (error: Throwable) {
        val failure = error.toCoreFailure()
        when (failure.code) {
            "conflict", "stale_catalog" -> PendingActionOutcome.GuardChanged(null)
            "not_found" -> PendingActionOutcome.ResolvedElsewhere
            "unsupported_capability", "unsupported" -> PendingActionOutcome.Unsupported
            else -> if (failure.retryable) PendingActionOutcome.Unconfirmed(failure)
            else PendingActionOutcome.Failed(failure)
        }
    }

    /**
     * The shared controller answers synchronously and does not retain an
     * uncertain answer identity, so there is never a native command to cancel.
     * Callers keep the settled card and refetch the authoritative snapshot.
     */
    override suspend fun cancelAnswer(
        scope: SessionRef,
        answerRef: AnswerRef,
    ): PendingActionOutcome = PendingActionOutcome.ResolvedElsewhere
}

private fun String.isPendingApproval(): Boolean {
    val token = lowercase().removePrefix("approval_state_")
    return token == "pending"
}

private fun ApprovalItem.guard(): Guard = Guard("$approvalId:$version")

private fun ApprovalItem.toPendingItem(): PendingItem = PendingItem.Approval(
    PendingApproval(
        approvalId = approvalId,
        title = toolName,
        body = reason,
        guard = guard(),
        expiresAtMillis = expiresAtUnixMs.takeIf { it > 0 },
    ),
)

private fun AppQuestionBatchView.guard(): Guard = Guard("$batchId:$phase")

private fun AppQuestionBatchView.toPendingItem(): PendingItem.Questions =
    PendingItem.Questions(
        QuestionBatch(
            batchId = batchId,
            questions = questions.map { item ->
                Question(
                    questionId = item.id,
                    kind = when {
                        item.options.isEmpty() -> QuestionKind.Open
                        item.multiSelect -> QuestionKind.MultiChoice
                        else -> QuestionKind.SingleChoice
                    },
                    prompt = item.question,
                    options = item.options.map { option ->
                        QuestionOption(
                            optionId = option.label,
                            label = option.label,
                            description = option.description,
                        )
                    },
                )
            },
            guard = guard(),
            title = batchId,
        ),
    )

/**
 * Draft and unresolved-send storage backed by Core's encrypted, Host-scoped
 * draft table.
 *
 * The unresolved send is a separate reserved row in the same store, so it gets
 * the same encryption, scope binding and Host-clear behavior without a schema
 * change. Its JSON holds the original send id, submitted text and follow mode.
 */
internal class DraftAdapter(private val owner: AndroidCore) : DraftPort {
    private fun controller(): AppControllerBridge = owner.appController()

    private fun appSession(scope: SessionRef, sessionId: String = scope.sessionId.value): AppSessionRef =
        AppSessionRef(scope.host.hostId.value, sessionId)

    override suspend fun load(scope: SessionRef): Outcome<String?> = outcomeOf {
        controller().readDraft(
            scope.host.hostId.value,
            scope.sessionId.value,
        )
    }

    override suspend fun save(scope: SessionRef, text: String): Outcome<Unit> = suspendOutcome {
        controller().dispatch(
            AppAction.SaveDraft(appSession(scope), text),
        )
    }

    override suspend fun clear(scope: SessionRef): Outcome<Unit> = suspendOutcome {
        controller().dispatch(AppAction.ClearDraft(appSession(scope)))
    }

    override suspend fun savePendingSend(
        scope: SessionRef,
        record: PendingSendRecord,
    ): Outcome<Unit> = suspendOutcome {
        controller().dispatch(
            AppAction.SaveDraft(
                appSession(scope, pendingSendStorageKey(scope.sessionId.value)),
                encodePendingSend(record),
            ),
        )
    }

    override suspend fun loadPendingSend(
        scope: SessionRef,
    ): Outcome<PendingSendRecord?> = outcomeOf {
        val encoded = controller().readDraft(
            scope.host.hostId.value,
            pendingSendStorageKey(scope.sessionId.value),
        ) ?: return@outcomeOf null
        decodePendingSend(encoded)
    }

    override suspend fun clearPendingSend(scope: SessionRef): Outcome<Unit> = suspendOutcome {
        controller().dispatch(
            AppAction.ClearDraft(appSession(scope, pendingSendStorageKey(scope.sessionId.value))),
        )
    }
}

/**
 * Approvals survive a Host that cannot answer questions. Only an empty approval
 * set turns a question failure into the whole list's result.
 */
private fun pendingListAfterQuestionFailure(
    approvals: List<PendingItem>,
    failure: CoreFailure,
): PendingListResult = if (approvals.isNotEmpty()) {
    PendingListResult.Current(approvals)
} else {
    when (failure.code) {
        ConversationFailureCodes.CAPABILITY_MISSING,
        ConversationFailureCodes.NOT_FOUND,
        -> PendingListResult.Unsupported

        else -> if (failure.retryable) {
            PendingListResult.Unavailable(failure)
        } else {
            PendingListResult.Stale(failure)
        }
    }
}

/**
 * Reserved draft row for one unresolved send. The prefix keeps it inside the
 * same encrypted, Host-scoped draft storage without colliding with a real
 * session id; message text never reaches diagnostics.
 */
private const val PENDING_SEND_KEY_PREFIX = "whalerein.pending-send.v1/"

private fun pendingSendStorageKey(sessionId: String): String =
    PENDING_SEND_KEY_PREFIX + sessionId

private fun encodePendingSend(record: PendingSendRecord): String =
    Json.encodeToString(PendingSendRecord.serializer(), record)

private fun decodePendingSend(encoded: String): PendingSendRecord =
    Json.decodeFromString(PendingSendRecord.serializer(), encoded)
