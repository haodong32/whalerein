import WhaleReinMobile

// Keep wire labels and fallback values at the UniFFI boundary so features
// can use domain types without understanding Core's serialized values.
extension LiveSessionService {
    static func map(questions view: WhaleReinMobile.QuestionsView) -> QuestionsState {
        QuestionsState(
            freshness: QuestionFreshness(bindingLabel: view.freshness),
            stamp: view.stamp.map {
                QuestionStamp(observationEpoch: $0.observationEpoch, revision: $0.revision)
            },
            batches: view.batches.map(map(questionBatch:)),
            error: view.error,
            truncatedForDisplay: view.truncatedForDisplay,
            batchCount: Int(view.batchCount)
        )
    }

    static func map(page view: WhaleReinMobile.QuestionPageView) -> QuestionPage {
        QuestionPage(
            batches: view.batches.map(map(questionBatch:)),
            nextCursor: view.nextCursor,
            stamp: view.stamp.map {
                QuestionStamp(observationEpoch: $0.observationEpoch, revision: $0.revision)
            },
            complete: view.complete
        )
    }

    static func map(questionBatch view: WhaleReinMobile.QuestionBatchView) -> QuestionBatch {
        QuestionBatch(
            sessionID: view.sessionId,
            batchID: view.batchId,
            sourceEpoch: view.sourceEpoch,
            version: view.version,
            digestHex: view.digestHex,
            phase: view.phase,
            questions: view.questions.map(map(questionItem:)),
            answerable: view.answerable,
            contentUnavailable: view.contentUnavailable
        )
    }

    private static func map(questionItem view: WhaleReinMobile.QuestionItemView) -> QuestionItem {
        QuestionItem(
            id: view.id,
            question: view.question,
            detail: view.detail,
            header: view.header,
            options: view.options.map {
                QuestionOption(label: $0.label, description: $0.description)
            },
            multiSelect: view.multiSelect,
            intent: view.intent.map { intent in
                QuestionIntent(
                    kind: intent.kind,
                    approve: intent.approve,
                    reject: intent.reject,
                    always: intent.always,
                    callID: intent.callId,
                    subject: intent.subject.map {
                        QuestionSubject(name: $0.name, icon: $0.icon)
                    },
                    displayQuestion: intent.displayQuestion,
                    displayDetail: intent.displayDetail,
                    displayApprove: intent.displayApprove
                )
            }
        )
    }

    /// Rebuild the exact reviewed guard for Core. Content is carried for the
    /// UniFFI record shape; Core only revalidates the guard fields.
    static func map(questionBatch batch: QuestionBatch) -> WhaleReinMobile.QuestionBatchView {
        WhaleReinMobile.QuestionBatchView(
            sessionId: batch.sessionID,
            batchId: batch.batchID,
            sourceEpoch: batch.sourceEpoch,
            version: batch.version,
            digestHex: batch.digestHex,
            phase: batch.phase,
            questions: batch.questions.map { item in
                WhaleReinMobile.QuestionItemView(
                    id: item.id,
                    question: item.question,
                    detail: item.detail,
                    header: item.header,
                    options: item.options.map {
                        WhaleReinMobile.QuestionOptionView(
                            label: $0.label,
                            description: $0.description
                        )
                    },
                    multiSelect: item.multiSelect,
                    intent: item.intent.map { intent in
                        WhaleReinMobile.QuestionIntentView(
                            kind: intent.kind,
                            approve: intent.approve,
                            reject: intent.reject,
                            always: intent.always,
                            callId: intent.callID,
                            subject: intent.subject.map {
                                WhaleReinMobile.QuestionSubjectView(
                                    name: $0.name,
                                    icon: $0.icon
                                )
                            },
                            displayQuestion: intent.displayQuestion,
                            displayDetail: intent.displayDetail,
                            displayApprove: intent.displayApprove
                        )
                    }
                )
            },
            answerable: batch.answerable,
            contentUnavailable: batch.contentUnavailable
        )
    }

    static func map(answer: QuestionAnswer) -> WhaleReinMobile.QuestionAnswerView {
        WhaleReinMobile.QuestionAnswerView(
            id: answer.id,
            selected: answer.selected,
            custom: answer.custom
        )
    }

    static func map(session view: WhaleReinMobile.SessionSummaryView) -> SessionSummary {
        SessionSummary(
            sessionId: view.sessionId,
            title: view.title,
            updatedAtUnixMs: view.updatedAtUnixMs,
            cwd: view.cwd,
            running: view.running,
            archived: view.archived,
            agentId: view.instanceId.isEmpty ? nil : view.instanceId
        )
    }

    static func map(queue view: WhaleReinMobile.PendingQueueView) -> QueueSnapshot {
        QueueSnapshot(
            available: view.available,
            running: view.running,
            items: view.items.map(map(queueItem:))
        )
    }

    private static func map(queueItem view: WhaleReinMobile.PendingQueueItemView) -> QueueItem {
        QueueItem(
            itemID: view.itemId,
            placement: view.placement,
            deliveryID: view.deliveryId,
            blocks: view.blocks.map { block in
                switch block {
                case .text(let text):
                    return .text(text)
                case .attachment(let mediaType, let name, let size, let available):
                    return .attachment(
                        mediaType: mediaType,
                        name: name,
                        size: size,
                        available: available
                    )
                case .unavailable:
                    return .unavailable
                }
            },
            actions: view.actions.compactMap(QueueAction.init(rawValue:))
        )
    }

    static func map(queueAction action: QueueAction) -> WhaleReinMobile.QueueAction {
        switch action {
        case .edit: return .edit
        case .remove: return .remove
        case .promote: return .promote
        }
    }

    static func map(wait view: WhaleReinMobile.WaitResultView) -> WaitResult {
        WaitResult(
            waitID: view.waitId,
            hostID: view.hostId,
            sessionID: view.sessionId,
            outcome: map(waitOutcome: view.outcome),
            state: view.state.map { state in
                WaitSnapshot(
                    active: state.active,
                    running: state.running,
                    queueAvailable: state.queueAvailable,
                    pendingInput: state.pendingInput
                )
            },
            errorCode: view.errorCode
        )
    }

    private static func map(waitOutcome outcome: WhaleReinMobile.WaitOutcome) -> WaitOutcome {
        switch outcome {
        case .idle: return .idle
        case .inputRequired: return .inputRequired
        case .timeout: return .timeout
        case .cancelled: return .cancelled
        case .failed: return .failed
        }
    }

    static func map(capabilities view: SessionCapabilitiesView, running: Bool) -> SessionCapabilities {
        let modes = Set(view.deliveryModes.map { $0.lowercased() })
        return SessionCapabilities(
            running: running,
            supportsSteer: modes.contains("steer"),
            supportsQueue: modes.contains("enqueue_after_run") || modes.contains("queue"),
            supportsStartIfIdle: modes.contains("start_if_idle"),
            supportsInterrupt: view.interrupt,
            supportsQueueRead: view.pendingQueueRead,
            supportsQueueEdit: view.pendingQueueEdit,
            supportsQueueRemove: view.pendingQueueRemove,
            supportsQueuePromote: view.pendingQueueSteer,
            supportsHistoryPage: view.historyPage,
            supportsHistoryExact: view.historyExact,
            supportsAttachments: view.attachments,
            supportsReasoning: view.liveReasoning,
            supportsToolActivity: view.toolActivity
        )
    }

    static func map(approval view: ApprovalView) -> Approval {
        Approval(
            approvalId: view.approvalId,
            sessionId: view.sessionId,
            toolName: view.toolName,
            callId: view.callId,
            reason: view.reason,
            version: Int(view.version),
            expiresAtUnixMs: view.expiresAtUnixMs,
            digestHex: view.digestHex,
            state: map(approvalState: view.state),
            // The Host already bounded and masked these facts; carry them
            // through verbatim. An empty fact stays absent instead of being
            // guessed from the tool name or reason, and an unknown
            // availability fails closed as `.unavailable`.
            review: ApprovalReviewDetails(
                action: nilIfEmpty(view.reviewAction),
                target: nilIfEmpty(view.reviewTarget),
                impact: nilIfEmpty(view.reviewImpact),
                availability: ApprovalReviewAvailability(
                    bindingLabel: view.reviewAvailability
                )
            )
        )
    }

    /// A Host-supplied review fact is absent when its bounded value is empty.
    static func nilIfEmpty(_ value: String) -> String? {
        value.isEmpty ? nil : value
    }

    static func map(message view: MessageView) -> ConversationMessage {
        ConversationMessage(
            messageId: view.messageId,
            role: map(role: view.role),
            blocks: view.blocks.map { block in
                ConversationBlock(
                    blockId: block.blockId,
                    kind: map(blockKind: block.kind),
                    text: block.text,
                    toolName: block.toolName,
                    toolActivity: block.toolActivity.map(map(toolActivity:)),
                    attachment: block.attachment.map(map(attachment:))
                )
            },
            createdAtUnixMs: view.createdAtUnixMs,
            deliveryId: view.deliveryId
        )
    }

    static func map(command view: CommandView, delivery: DeliveryChoice?) -> CommandReceipt {
        CommandReceipt(
            commandId: view.commandId,
            requestId: view.requestId,
            status: map(commandStatus: view.status),
            delivery: delivery,
            messageId: view.messageId,
            deliveryId: view.deliveryId
        )
    }

    static func map(role: String) -> MessageRole {
        switch role.lowercased() {
        case "user": return .user
        case "assistant": return .assistant
        case "tool": return .tool
        case "notice": return .notice
        default: return .system
        }
    }

    static func map(blockKind: String) -> BlockKind {
        switch blockKind.lowercased() {
        case "text": return .text
        case "reasoning": return .reasoning
        case "tool": return .tool
        case "attachment": return .attachment
        case "question": return .question
        case "notice": return .notice
        default: return .notice
        }
    }

    /// Maps a Source approval state string. `unavailable` and
    /// `resolved_elsewhere` are distinct from `changed`, so a dead request does
    /// not display a misleading "review the latest version" message and cannot
    /// look actionable.
    static func map(approvalState: String) -> ApprovalState {
        switch approvalState.lowercased() {
        case "pending": return .pending
        case "approved", "allowed": return .allowed
        case "rejected": return .rejected
        case "expired": return .expired
        case "changed", "stale": return .changed
        case "unavailable", "session_unavailable", "deleted", "not_found":
            return .unavailable
        case "resolved_elsewhere", "resolved": return .resolvedElsewhere
        default: return .changed
        }
    }

    static func map(outcome: String) -> AttemptOutcome {
        switch outcome.lowercased() {
        case "committed": return .completed
        case "interrupted": return .cancelled
        default: return .failed
        }
    }

    static func map(operationStatus status: CommandStatus) -> OperationStatus {
        switch status {
        case .accepted: return .accepted
        case .confirmed: return .confirmed
        case .uncertain: return .uncertain
        case .rejected, .cancelled: return .failed
        }
    }

    private static func map(commandStatus status: String) -> CommandStatus {
        switch status.lowercased() {
        case "succeeded", "confirmed": return .confirmed
        case "received", "host_accepted", "accepted": return .accepted
        case "rejected": return .rejected
        case "cancelled", "approval_rejected": return .cancelled
        default: return .uncertain
        }
    }

    static func map(delivery: DeliveryChoice) -> WhaleReinMobile.DeliveryChoice {
        switch delivery {
        case .send: return .send
        case .steer: return .steer
        case .queue: return .queue
        }
    }

    static func map(error: MobileError) -> AppErrorCode {
        map(code: error.code)
    }

    /// Maps a stable Core/binding error code. Upgrade conditions have their own
    /// non-retryable cases so the app can present an upgrade prompt instead of a
    /// generic retryable failure.
    static func map(code: String) -> AppErrorCode {
        switch code {
        case "invalid_input": return .invalidInput
        case "not_paired": return .notPaired
        case "not_found": return .unavailable
        case "revoked": return .revoked
        case "host_offline": return .hostOffline
        case "quota_exhausted": return .quotaExhausted
        case "conflict": return .conflict
        case "timeout": return .timeout
        case "cancelled": return .cancelled
        case "stale_history": return .staleHistory
        case "security": return .security
        case "unavailable": return .unavailable
        case "protocol_version_incompatible": return .protocolVersionIncompatible
        case "unsupported_capability": return .unsupportedCapability
        default: return .internalError
        }
    }

    static func map(pairingCode: String?) -> AppErrorCode {
        switch pairingCode {
        case "security": return .fingerprintMismatch
        case "cancelled": return .cancelled
        case .some(let code): return map(code: code)
        case .none: return .internalError
        }
    }

    static func staticMessage(for code: AppErrorCode) -> String {
        L10nKey.errorKey(for: code).string
    }
}
