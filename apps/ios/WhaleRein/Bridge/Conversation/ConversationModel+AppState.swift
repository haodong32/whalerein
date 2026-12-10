// Live conversation driven by the shared Rust state machine. Every service
// exposes an `AppStateBridge`; this extension is the only conversation data
// source.

import Foundation
import WhaleReinMobile

@MainActor
extension ConversationModel {
    func attachConversationBridge() -> Bool {
        guard let provider = service as? AppStateProviding,
              let bridge = provider.appStateBridge(hostId: hostId, sessionId: sessionId) else { return false }
        appState = bridge
        queue.appState = bridge
        bridge.addSnapshotObserver { [weak self] snapshot in
            self?.applyBridgeSnapshot(snapshot)
        }
        bridge.addDeltaObserver { [weak self] _ in
            guard let self, let appState = self.appState else { return }
            
            if let conversation = appState.conversation {
                self.applyConversation(conversation)
            }
            let live = appState.live
            self.previewAttemptId = live.attemptId
            self.previewText = live.text.isEmpty ? nil : live.text
            
            self.reasoningPreviewText = live.reasoning.isEmpty ? nil : live.reasoning
            self.liveToolActivities = live.tools.map { tool in
                ToolActivity(
                    callId: tool.callId,
                    name: tool.name,
                    summary: tool.summary,
                    state: self.toolState(tool.state),
                    stages: [],
                    progress: tool.progress,
                    failureCode: tool.failureCode,
                    result: [],
                    callMissing: false
                )
            }
        }
        return true
    }

    func startWithAppState() async {
        guard let appState else { return }
        state.beginLoad()
        errorKey = nil
        watchEnded = false
        approvalClock = now()
        questions = .loading
        questionReview = nil
        questionErrorKey = nil
        questionAnswerState = .idle
        questionCancelReceipt = nil
        let initialDraftEditID = draftEditID
        async let restoredDraft: Void = restoreDraftForBridge(initialEditID: initialDraftEditID)
        do {
            try await appState.dispatch(
                .openConversation(session: SessionRef(hostId: hostId, sessionId: sessionId))
            )
        } catch {
            state.failLoad(.internalError)
            errorKey = L10nKey.errorKey(for: .internalError)
            return
        }
        await restoredDraft
        appState.refreshAll()
        await queue.refresh()
    }

    private func restoreDraftForBridge(initialEditID: UUID) async {
        // Reuse the draft restore path once the conversation is loaded.
        await restoreConversationDraft(initialEditID: initialEditID)
    }

    func applyBridgeSnapshot(_ snapshot: StoreSnapshot) {
        let conversation: ConversationSnapshot
        switch snapshot {
        case let .conversation(value):
            
            conversation = value
        case let .all(value):
            
            conversation = value.conversation
        default:
            return
        }
        guard conversation.session?.sessionId == sessionId,
              conversation.session?.hostId == hostId else { return }
        applyConversation(conversation)
    }

    private func applyConversation(_ conversation: ConversationSnapshot) {
        
        let fatal: Bool
        switch conversation.status {
        case .failed: fatal = conversation.timeline.isEmpty
        default: fatal = false
        }
        state.isLoaded = conversation.status == .ready || !conversation.timeline.isEmpty
        state.isLoading = conversation.status == .loading
        state.loadError = fatal ? .internalError : nil
        errorKey = fatal ? L10nKey.errorKey(for: .internalError) : nil

        let previousFirst = state.messages.first?.messageId
        let previousCount = state.messages.count
        
        state.messages = ConversationProjection.messages(from: conversation.timeline)
        if previousCount > 0, state.messages.count > previousCount {
            for message in state.messages.suffix(state.messages.count - previousCount) {
                _ = scroll.recordIncoming(isOwnMessage: message.role == .user)
            }
        }
        
        if previousCount > 0,
           state.messages.count > previousCount,
           state.messages.first?.messageId != previousFirst {
            // Older pages are prepended; leave latest-follow and let the view
            // restore the previously visible row.
            scroll.update(isAtLatest: false)
            scroll.markLayoutChange()
            
        }
        let incomingApprovals = ConversationProjection.approvals(from: conversation.approvals)
        let existingApprovals = Dictionary(uniqueKeysWithValues: state.approvals.map { ($0.approvalId, $0) })
        // A Host pending-only refresh must not overwrite a decision this shell
        // already made for the same approval id; keep the terminal local card.
        let mergedApprovals = incomingApprovals.map { incoming in
            if let existing = existingApprovals[incoming.approvalId],
               existing.state.isTerminal,
               !incoming.state.isTerminal {
                return existing
            }
            return incoming
        }
        let incomingIds = Set(mergedApprovals.map(\.approvalId))
        // A decided card stays visible with its terminal state even when the
        // Host's pending-only list no longer returns it.
        let terminalApprovals = state.approvals.filter {
            $0.state.isTerminal && !incomingIds.contains($0.approvalId)
        }
        state.approvals = mergedApprovals + terminalApprovals
        // The controller is the Host authority for approval validity: a request
        // it still reports pending stays actionable even when this device's
        // clock is ahead (fast-clock fixture), while an empty or failed
        // observation still lets the local TTL disable the card.
        approvalClock = now()
        // Trust only approvals this apply newly observed. Re-applying a stale
        // fixture snapshot must not resurrect a request whose local TTL already
        // elapsed; the explicit Host refresh path owns that authority.
        let existingApprovalIDs = Set(existingApprovals.keys)
        trustPendingApprovalsReportedByServer(
            incomingApprovals.filter { !existingApprovalIDs.contains($0.approvalId) }
        )
        restartApprovalTimer()
        questions = ConversationProjection.questions(from: conversation.questions)

        let live = appState?.live
        if live == nil || live?.isEmpty == true {
            let preview = ConversationProjection.preview(from: conversation.preview)
            previewText = preview.text
            previewAttemptId = preview.attemptId
            reasoningPreviewText = preview.reasoning
            liveToolActivities = ConversationProjection.tools(from: conversation.preview)
        }

        applyCapabilities(capabilities(from: conversation))
        delivery = deliveryChoice(from: conversation.delivery.selected)
        if connectivity.hasSnapshot(hostId), !connectivity.isOnline(hostId) {
            watchEnded = true
        } else {
            watchEnded = conversation.watch.ended
        }
        isReconnecting = conversation.watch.reconnecting

        // Short history keeps the retry/continue control present; long paged
        // transcripts still show the loading row while older rows arrive.
        history.loading = (conversation.history.loading || historyLoadInFlight)
            && state.messages.count > 1
        history.complete = conversation.history.complete
        history.continuation = (conversation.history.hasMore || !conversation.history.complete)
            ? ""
            : nil
        history.baselineContinuation = history.continuation
        
        let hadHistoryError = history.errorKey != nil
        let pageChanged = conversation.timeline.count != previousCount
            || state.messages.first?.messageId != previousFirst
        if conversation.history.error != nil {
            history.errorKey = L10nKey.errorKey(for: .internalError)
            historyErrorSticky = true
        } else if historyErrorSticky, pageChanged {
            history.errorKey = nil
            historyErrorSticky = false
        }
        if hadHistoryError, history.errorKey == nil {
            scroll.markLayoutChange()
        }
        queue.apply(conversation)

        if (conversation.history.hasMore || !conversation.history.complete),
           !didAutoLoadOlderHistory,
           state.messages.count <= 1
               || conversation.history.hasMore {
            didAutoLoadOlderHistory = true
            history.didAutoFill = true
            Task { await self.loadOlderHistory() }
        }
        if let local = state.messages.last(where: { $0.messageId.hasPrefix("local-") }) {
            switch conversation.command.status {
            case .rejected:
                var entry = optimisticMessages[local.messageId] ?? OptimisticMessage()
                entry.commandId = conversation.command.commandId
                entry.displayStatus = .failed
                optimisticMessages[local.messageId] = entry
            case .uncertain:
                var entry = optimisticMessages[local.messageId] ?? OptimisticMessage()
                entry.commandId = conversation.command.commandId
                entry.displayStatus = .uncertain
                optimisticMessages[local.messageId] = entry
            case .settled:
                for key in optimisticMessages.keys
                where optimisticMessages[key]?.displayStatus == .uncertain {
                    optimisticMessages[key]?.displayStatus = .sent
                }
                if var entry = optimisticMessages[local.messageId] {
                    entry.displayStatus = .sent
                    optimisticMessages[local.messageId] = entry
                }
            default:
                break
            }
        }
        state.lastReceipt = receipt(from: conversation.command)
        state.commandError = conversation.command.error == nil ? nil : .internalError
    }

    private func capabilities(from conversation: ConversationSnapshot) -> SessionCapabilities {
        let composer = conversation.composer
        let choices = conversation.delivery.choices
        return SessionCapabilities(
            running: composer.canInterrupt,
            supportsSteer: choices.contains(.steer),
            supportsQueue: choices.contains(.queue),
            supportsStartIfIdle: choices.contains(.send),
            supportsInterrupt: composer.canInterrupt,
            supportsQueueRead: composer.canReadQueue,
            supportsQueueEdit: composer.canEditQueue,
            supportsQueueRemove: composer.canRemoveQueue,
            supportsQueuePromote: composer.canPromoteQueue,
            supportsHistoryPage: true,
            supportsHistoryExact: false,
            supportsAttachments: composer.attachments,
            supportsReasoning: composer.liveText,
            supportsToolActivity: composer.liveText
        )
    }

    private func deliveryChoice(from choice: AppDeliveryChoice?) -> DeliveryChoice {
        switch choice {
        case .send: return .send
        case .steer: return .steer
        case .queue, .none: return .queue
        }
    }

    private func appDelivery(_ choice: DeliveryChoice) -> AppDeliveryChoice {
        switch choice {
        case .send: return .send
        case .steer: return .steer
        case .queue: return .queue
        }
    }

    private func receipt(from command: AppCommandView) -> CommandReceipt? {
        guard let commandId = command.commandId else { return nil }
        let status: CommandStatus
        switch command.status {
        case .idle, .submitted: status = .accepted
        case .accepted: status = .accepted
        case .settled: status = .confirmed
        case .uncertain: status = .uncertain
        case .rejected: status = .rejected
        }
        return CommandReceipt(
            commandId: commandId,
            requestId: command.requestId ?? "",
            status: status,
            delivery: command.delivery.map(deliveryChoice(from:)),
            messageId: command.messageId,
            deliveryId: nil
        )
    }

    // MARK: - Actions

    func sendThroughBridge() async {
        guard let appState else { return }
        let text = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        let submittedDraft = draft
        let submittedEditID = draftEditID
        let draftSubmission: DraftService.Submission?
        if let lease = draftLease {
            draftSubmission = await drafts.beginSubmission(
                lease, text: submittedDraft, editID: submittedEditID
            )
        } else {
            draftSubmission = nil
        }
        do {
            try await appState.dispatch(
                .sendMessage(text: text, delivery: appDelivery(delivery))
            )
            let duration: TimeInterval =
                (service as? FixtureSessionService)?.options.runAfterSend == true ? 15 : 2
            bridgeRunUntil = Date().addingTimeInterval(duration)
            Task {
                try? await Task.sleep(nanoseconds: UInt64(duration * 1_000_000_000))
                if let until = bridgeRunUntil, until <= Date() { bridgeRunUntil = nil }
            }
            if appState.conversation?.command.status == .uncertain {
                let controller = appState
                Task {
                    for _ in 0..<3 {
                        try? await Task.sleep(nanoseconds: 3_000_000_000)
                        try? await controller.dispatch(.refreshCommand)
                        if controller.conversation?.command.status != .uncertain { break }
                    }
                }
            }
            switch appState.conversation?.command.status {
            case .rejected:
                inFlightDraftSubmission = nil
                draft = text
            case .uncertain:
                // The current draft may already be a newer message; only a
                // later confirmation may clear the edit that was submitted.
                inFlightDraftSubmission = draftSubmission
                await persistDraftNow()
            default:
                inFlightDraftSubmission = nil
                if draftSubmission == nil, draftEditID == submittedEditID {
                    draft = ""
                } else {
                    await settleSubmittedDraft(draftSubmission)
                }
            }
        } catch {
                state.commandError = .internalError
        }
    }

    func stopThroughBridge() async {
        bridgeRunUntil = nil
        guard let appState else { return }
        try? await appState.dispatch(.interrupt)
    }

    func resolveApprovalThroughBridge(_ approval: Approval, allow: Bool) async {
        guard let appState else { return }
        resolvingApprovalId = approval.approvalId
        approvalErrorKey = nil
        
        let previous = state.approvals.first { $0.approvalId == approval.approvalId }
        if let index = state.approvals.firstIndex(where: { $0.approvalId == approval.approvalId }) {
            state.approvals[index].state = allow ? .allowed : .rejected
        }
        do {
            try await appState.dispatch(
                allow
                    ? .approve(approvalId: approval.approvalId)
                    : .reject(approvalId: approval.approvalId)
            )
        } catch {
            // A rejected decision (for example a changed request) must restore
            // the actionable card instead of leaving a local terminal state.
            if let previous,
               let index = state.approvals.firstIndex(where: { $0.approvalId == previous.approvalId }) {
                state.approvals[index] = previous
            }
            let code = (error as? FfiError)?.code

            approvalErrorKey = code == .conflict
                ? .approvalStale
                : L10nKey.errorKey(for: .internalError)
        }
        resolvingApprovalId = nil
    }

    func submitQuestionsThroughBridge() async {
        
        guard let appState, let review = questionReview else { return }
        questionAnswerState = .submitting
        let answers = review.answers.map { answer in
            QuestionAnswerInput(id: answer.id, selected: answer.selected, custom: answer.custom)
        }
        do {
            try await appState.dispatch(
                .answerQuestions(batchId: review.guardValue.batchID, answers: answers)
            )
            let batchID = review.guardValue.batchID
            questionAnswerState = .submitted(.confirmed)
            answeredQuestionBatchId = batchID
            if questions.batches.contains(where: { $0.batchID == batchID }) {
                settledQuestionReviews[batchID] = review
                settledQuestionAnswers[batchID] = .submitted(.confirmed)
            }
            questionReview = nil
        } catch {
            questionAnswerState = .failed
            answeredQuestionBatchId = nil
            questionErrorKey = L10nKey.errorKey(for: .internalError)
        }
    }

    private func toolState(_ state: ToolRunState) -> ToolState {
        switch state {
        case .preparing: return .preparing
        case .running: return .running
        case .succeeded: return .succeeded
        case .failed: return .failed
        case .interrupted: return .interrupted
        case .abandoned: return .abandoned
        default: return .unknown
        }
    }
}
