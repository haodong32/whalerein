// Conversation, attachment, approval, question, and queue actions on AppStateBridge.

import Foundation
import WhaleReinMobile

@MainActor
extension AppStateBridge {
    var openHostId: String { conversation?.session?.hostId ?? "" }
    var openSessionId: String { conversation?.session?.sessionId ?? "" }

    var effectiveDelivery: AppDeliveryChoice {
        let available = conversation?.delivery.choices ?? [.queue]
        if let selected = selectedDelivery, available.contains(selected) { return selected }
        if let rustSelected = conversation?.delivery.selected, available.contains(rustSelected) {
            return rustSelected
        }
        return conversation?.delivery.defaultChoice ?? available.first ?? .queue
    }

    var isConversationRunning: Bool {
        conversation?.running == true
    }

    func agentName(forRow row: SessionRow?) -> String? {
        guard let row else { return nil }
        if let name = row.agentName, !name.isEmpty { return name }
        guard !row.instanceId.isEmpty else { return nil }
        return sessionAgents.first(where: { $0.agentId == row.instanceId })?.name
    }

    func attachmentTransfer(for session: SessionRef, ref: String) -> AttachmentTransfer? {
        attachments?.transfers.first(where: { $0.session == session && $0.attachmentRef == ref })
    }

    func toggleBlockExpansion(_ blockId: String) {
        if expandedBlockIds.contains(blockId) {
            expandedBlockIds.remove(blockId)
        } else {
            expandedBlockIds.insert(blockId)
        }
    }

    @discardableResult
    func startOpeningConversation(hostId: String, sessionId: String, title: String) -> Task<Void, Never> {
        draftSaveTask?.cancel()
        draftSaveTask = nil
        let switchingSession = openHostId != hostId || openSessionId != sessionId
        flushCurrentDraftIfNeeded(nextHostId: hostId, nextSessionId: sessionId)
        if switchingSession {
            draftText = ""
        }
        openSessionTitle = title
        resetLivePreview()
        expandedBlockIds.removeAll()
        conversationActionError = nil
        conversationGeneration &+= 1
        let generation = conversationGeneration
        let previous = conversationLifecycleTask
        previous?.cancel()
        let ref = SessionRef(hostId: hostId, sessionId: sessionId)
        let task = Task { [weak self] in
            // Let any in-flight close finish before opening the replacement so
            // a stale CloseConversation can never race ahead of or abort OpenConversation.
            await previous?.value
            guard let self, !Task.isCancelled, self.conversationGeneration == generation else { return }
            do {
                try await self.dispatch(.openConversation(session: ref))
                self.refresh(.conversation)
                self.refresh(.sessionManagement)
            } catch {
                self.refresh(.conversation)
                if self.conversationGeneration == generation {
                    self.conversationActionError = Self.errorKey(for: error)
                }
            }
            guard !Task.isCancelled, self.conversationGeneration == generation else { return }
            try? await self.dispatch(.loadDraft(session: ref))
            self.refresh(.conversation)
            guard self.conversationGeneration == generation,
                  self.openHostId == hostId,
                  self.openSessionId == sessionId
            else { return }
            if self.draftText.isEmpty {
                self.draftText = self.conversation?.draft ?? ""
            }
            self.selectedDelivery = self.conversation?.delivery.selected ?? self.conversation?.delivery.defaultChoice
            await self.refreshHiddenOpenSessionDetails()
        }
        conversationLifecycleTask = task
        return task
    }

    func openConversation(hostId: String, sessionId: String, title: String) async {
        await startOpeningConversation(hostId: hostId, sessionId: sessionId, title: title).value
    }

    /// Background suspension: cancel the pending debounce, persist the open
    /// draft and stop the Core watch. The scene transition awaits this inside
    /// its bounded OS background assertion, so the draft reaches Core and the
    /// watch stops before the assertion ends, and a foreground resume
    /// reconnects only after the watch has actually stopped. iOS bounds the
    /// assertion window; a 60-second Core dispatch can outlive it and be cut
    /// off if the process is suspended.
    ///
    /// The pause joins the serial conversation lifecycle: an in-flight open or
    /// close settles first, so a pause dispatch can never run ahead of
    /// `OpenConversation` and leave Core paused before the open starts its
    /// watch. Conversely a newer open/close cancels this pause before its
    /// dispatch, so a replacement never runs after the pause.
    func pauseConversation() async {
        draftSaveTask?.cancel()
        draftSaveTask = nil
        resetLivePreview()
        let previous = conversationLifecycleTask
        let task = Task { [weak self] in
            // Wait for (never cancel) the in-flight lifecycle action: the pause
            // must observe its settled conversation before stopping the watch.
            await previous?.value
            guard let self, !Task.isCancelled else { return }
            await self.flushCurrentDraftAndWait(nextHostId: nil, nextSessionId: nil)
            guard !Task.isCancelled else { return }
            try? await self.dispatch(.pauseConversation)
            self.refresh(.conversation)
        }
        conversationLifecycleTask = task
        await task.value
    }

    func reconnectConversation() async {
        conversationActionError = nil
        do {
            try await dispatch(.reconnectConversation)
            refresh(.conversation)
        } catch {
            refresh(.conversation)
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func closeConversation() {
        draftSaveTask?.cancel()
        draftSaveTask = nil
        resetLivePreview()
        flushCurrentDraftIfNeeded(nextHostId: nil, nextSessionId: nil)
        draftText = ""
        conversationGeneration &+= 1
        let generation = conversationGeneration
        let previous = conversationLifecycleTask
        previous?.cancel()
        conversationLifecycleTask = Task { [weak self] in
            // Serialize behind any in-flight open so an already-launched
            // OpenConversation cannot run after CloseConversation and resurrect the session.
            await previous?.value
            guard let self, self.conversationGeneration == generation else { return }
            try? await self.dispatch(.closeConversation)
            if self.conversationGeneration == generation {
                self.refresh(.conversation)
            }
        }
    }

    func saveDraftDebounced() {
        let hostId = openHostId
        let sessionId = openSessionId
        guard !hostId.isEmpty, !sessionId.isEmpty else { return }
        let text = draftText
        draftSaveTask?.cancel()
        draftSaveTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(300))
            guard !Task.isCancelled, let self else { return }
            guard self.openHostId == hostId, self.openSessionId == sessionId else { return }
            let ref = SessionRef(hostId: hostId, sessionId: sessionId)
            if text.isEmpty {
                try? await self.dispatch(.clearDraft(session: ref))
            } else {
                try? await self.dispatch(.saveDraft(session: ref, text: text))
            }
        }
    }

    private func pendingDraftFlush(nextHostId: String?, nextSessionId: String?) -> AppAction? {
        let hostId = openHostId
        let sessionId = openSessionId
        guard !hostId.isEmpty, !sessionId.isEmpty else { return nil }
        if hostId == nextHostId && sessionId == nextSessionId { return nil }
        let ref = SessionRef(hostId: hostId, sessionId: sessionId)
        let text = draftText
        return text.isEmpty
            ? .clearDraft(session: ref)
            : .saveDraft(session: ref, text: text)
    }

    private func flushCurrentDraftIfNeeded(nextHostId: String?, nextSessionId: String?) {
        guard let action = pendingDraftFlush(
            nextHostId: nextHostId,
            nextSessionId: nextSessionId
        ) else { return }
        dispatchIgnoringFailure(action)
    }

    /// Awaiting draft flush for background suspension. The write must be
    /// durable before the ordered transition ends its bounded background
    /// assertion.
    private func flushCurrentDraftAndWait(nextHostId: String?, nextSessionId: String?) async {
        guard let action = pendingDraftFlush(
            nextHostId: nextHostId,
            nextSessionId: nextSessionId
        ) else { return }
        await dispatchQuietly(action)
    }

    /// Send the current draft with an explicit delivery choice. The choice is
    /// policy input from Core's capability projection, never re-derived here.
    func send(delivery: AppDeliveryChoice) async {
        let text = draftText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty, !isSending else { return }
        let hostId = openHostId
        let sessionId = openSessionId
        draftSaveTask?.cancel()
        draftSaveTask = nil
        draftText = ""
        scrollToBottomNonce &+= 1
        isSending = true
        conversationActionError = nil
        defer { isSending = false }
        do {
            try await dispatch(.sendMessage(text: text, delivery: delivery))
            guard openHostId == hostId, openSessionId == sessionId else { return }
            refresh(.conversation)
            refresh(.sessionList)
        } catch {
            guard openHostId == hostId, openSessionId == sessionId else { return }
            refresh(.conversation)
            conversationActionError = Self.errorKey(for: error)
            let hasLocalBubble = conversation?.timeline.contains(where: { item in
                item.state == .failed || item.state == .pending
            }) ?? false
            if !hasLocalBubble && draftText.isEmpty {
                draftText = text
            }
        }
    }

    func interruptTurn() async {
        guard conversation?.composer.interrupting != true else { return }
        conversationActionError = nil
        do {
            try await dispatch(.interrupt)
            refresh(.conversation)
            refresh(.sessionList)
        } catch {
            refresh(.conversation)
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func discardLocalItem(_ itemId: String) async {
        do {
            try await dispatch(.discardLocalItem(itemId: itemId))
            refresh(.conversation)
        } catch {
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func resend(itemId: String? = nil, text: String) async {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !isSending else { return }
        let hostId = openHostId
        let sessionId = openSessionId
        let delivery: AppDeliveryChoice = if isConversationRunning {
            effectiveDelivery
        } else if conversation?.delivery.choices.contains(.send) == true {
            .send
        } else {
            conversation?.delivery.defaultChoice ?? effectiveDelivery
        }
        isSending = true
        conversationActionError = nil
        defer { isSending = false }
        if let itemId, !itemId.isEmpty {
            try? await dispatch(.discardLocalItem(itemId: itemId))
        }
        do {
            try await dispatch(.sendMessage(text: trimmed, delivery: delivery))
            guard openHostId == hostId, openSessionId == sessionId else { return }
            refresh(.conversation)
            refresh(.sessionList)
        } catch {
            guard openHostId == hostId, openSessionId == sessionId else { return }
            refresh(.conversation)
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func recoverCurrentSend(operationId: String? = nil) async {
        do {
            if let operationId, !operationId.isEmpty {
                try await dispatch(.recoverRetainedSend(operationId: operationId, follow: true))
            } else {
                try await dispatch(.recoverSend)
            }
            refresh(.conversation)
        } catch {
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func loadOlderHistory() async {
        do {
            try await dispatch(.loadOlderHistory)
            refresh(.conversation)
        } catch {
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func resolveApproval(id: String, allow: Bool) async {
        guard resolvingApprovalId == nil else { return }
        resolvingApprovalId = id
        conversationActionError = nil
        defer { resolvingApprovalId = nil }
        do {
            try await dispatch(allow ? .approve(approvalId: id) : .reject(approvalId: id))
            refresh(.conversation)
            refresh(.sessionList)
        } catch {
            refresh(.conversation)
            refresh(.sessionList)
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func answerQuestions(batchId: String, answers: [QuestionAnswerInput]) async {
        guard submittingQuestionBatchId == nil else { return }
        submittingQuestionBatchId = batchId
        conversationActionError = nil
        defer { submittingQuestionBatchId = nil }
        do {
            try await dispatch(.answerQuestions(batchId: batchId, answers: answers))
            refresh(.conversation)
            refresh(.sessionList)
        } catch {
            refresh(.conversation)
            refresh(.sessionList)
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func cancelQuestion(batchId: String) async {
        guard submittingQuestionBatchId == nil else { return }
        submittingQuestionBatchId = batchId
        conversationActionError = nil
        defer { submittingQuestionBatchId = nil }
        do {
            try await dispatch(.cancelQuestion(batchId: batchId))
            refresh(.conversation)
            refresh(.sessionList)
        } catch {
            refresh(.conversation)
            refresh(.sessionList)
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func performQueueAction(itemId: String, action: QueueItemAction, text: String? = nil) async {
        conversationActionError = nil
        do {
            try await dispatch(.queueAction(itemId: itemId, action: action, text: text))
            refresh(.conversation)
        } catch {
            conversationActionError = Self.errorKey(for: error)
        }
    }
}
