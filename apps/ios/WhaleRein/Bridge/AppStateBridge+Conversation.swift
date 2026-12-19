// Conversation, attachment, approval, question, and queue actions on AppStateBridge.

import Foundation
import WhaleReinMobile

@MainActor
extension AppStateBridge {
    var openHostId: String { conversation?.session?.hostId ?? "" }
    var openSessionId: String { conversation?.session?.sessionId ?? "" }

    /// Build the generation-bound target for a scoped action. The generation is
    /// captured before the action starts its first await so reopening the same
    /// session later cannot let this action address the new opening.
    private func rawConversationTarget(
        hostId: String,
        sessionId: String
    ) throws -> ScopedConversationTarget {
        guard !hostId.isEmpty, !sessionId.isEmpty else {
            throw SessionServiceError(.notOpen)
        }
        guard openHostId == hostId, openSessionId == sessionId else {
            throw SessionServiceError(.notOpen)
        }
        // The snapshot can lag the opening (cold launch, reconnect reconciliation)
        // while the open identity is already set; a stale generation would be
        // rejected by Core as `not_open` before the action ever runs. Read the
        // current conversation once so the action is bound to the live opening.
        refresh(.conversation)
        guard openHostId == hostId,
              openSessionId == sessionId,
              let generation = conversation?.generation,
              generation != 0
        else {
            throw SessionServiceError(.notOpen)
        }
        return ScopedConversationTarget(
            session: SessionRef(hostId: hostId, sessionId: sessionId),
            generation: generation
        )
    }

    private func conversationTarget(
        hostId: String,
        sessionId: String
    ) throws -> ScopedConversationTarget {
        let target = try rawConversationTarget(hostId: hostId, sessionId: sessionId)
        guard routeMatches(hostId: hostId, sessionId: sessionId) else {
            throw SessionServiceError(.notOpen)
        }
        return target
    }

    /// Identify the session a failed send was meant for even when the target
    /// could not be captured as current (for example after a route move), so
    /// its text can still be restored to that session's draft.
    private func failedSendTarget(
        hostId: String,
        sessionId: String
    ) -> ScopedConversationTarget? {
        guard !hostId.isEmpty, !sessionId.isEmpty else { return nil }
        return ScopedConversationTarget(
            session: SessionRef(hostId: hostId, sessionId: sessionId),
            generation: 0
        )
    }

    private func routeMatches(hostId: String, sessionId: String) -> Bool {
        guard let route = conversationRoute else { return true }
        return route.hostId == hostId && route.sessionId == sessionId
    }

    /// Whether an in-flight action still belongs to the visible Core open
    /// generation and route. Late errors from a replaced session must not
    /// surface on whatever is open now.
    private func isCurrentScopedTarget(_ target: ScopedConversationTarget) -> Bool {
        openHostId == target.session.hostId
            && openSessionId == target.session.sessionId
            && conversation?.generation == target.generation
            && routeMatches(
                hostId: target.session.hostId,
                sessionId: target.session.sessionId
            )
    }

    private func shouldSurfaceActionError(
        hostId: String,
        sessionId: String,
        target: ScopedConversationTarget?
    ) -> Bool {
        if let target {
            return isCurrentScopedTarget(target)
        }
        return openHostId == hostId
            && openSessionId == sessionId
            && routeMatches(hostId: hostId, sessionId: sessionId)
    }

    /// Restore text cleared by a failed send/resend. If the target is still the
    /// visible generation, return it to the composer; otherwise persist it for
    /// the original session without touching the newly visible route.
    private func restoreFailedSendDraft(
        _ text: String,
        target: ScopedConversationTarget?,
        hasLocalBubble: Bool
    ) async {
        guard let target else {
            if !hasLocalBubble && draftText.isEmpty {
                draftText = text
            }
            return
        }
        if isCurrentScopedTarget(target) {
            if !hasLocalBubble && draftText.isEmpty {
                draftText = text
                await dispatchBestEffort(.saveDraft(session: target.session, text: text))
            }
            return
        }
        let existing: String? = (try? readDraft(
            hostId: target.session.hostId,
            sessionId: target.session.sessionId
        )) ?? nil
        if existing?.isEmpty ?? true {
            await dispatchBestEffort(.saveDraft(session: target.session, text: text))
        }
    }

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
        let ref = SessionRef(hostId: hostId, sessionId: sessionId)
        let switchingSession = conversationRoute != ref
        flushCurrentDraftIfNeeded(nextHostId: hostId, nextSessionId: sessionId)
        if switchingSession {
            draftText = ""
        }
        conversationRoute = ref
        openSessionTitle = title
        resetLivePreview()
        expandedBlockIds.removeAll()
        conversationActionError = nil
        conversationGeneration &+= 1
        let generation = conversationGeneration
        let previous = conversationLifecycleTask
        previous?.cancel()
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
            await self.dispatchBestEffort(.loadDraft(session: ref))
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
            await self.dispatchBestEffort(.pauseConversation)
            self.refresh(.conversation)
        }
        conversationLifecycleTask = task
        await task.value
    }

    func reconnectConversation() async {
        conversationActionError = nil
        let hostId = openHostId
        let sessionId = openSessionId
        let route = conversationRoute
        let generation = conversation?.generation
        let previous = conversationLifecycleTask
        let task = Task { [weak self] in
            await previous?.value
            guard let self, !Task.isCancelled else { return }
            do {
                try await self.dispatch(.reconnectConversation)
                self.refresh(.conversation)
            } catch {
                guard self.openHostId == hostId,
                      self.openSessionId == sessionId,
                      self.conversation?.generation == generation,
                      self.conversationRoute == route
                else { return }
                self.refresh(.conversation)
                self.conversationActionError = Self.errorKey(for: error)
            }
        }
        conversationLifecycleTask = task
        await task.value
    }

    func closeConversation() {
        draftSaveTask?.cancel()
        draftSaveTask = nil
        resetLivePreview()
        flushCurrentDraftIfNeeded(nextHostId: nil, nextSessionId: nil)
        conversationRoute = nil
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
            await self.dispatchBestEffort(.closeConversation)
            if self.conversationGeneration == generation {
                self.refresh(.conversation)
            }
        }
    }

    func saveDraftDebounced() {
        guard let route = conversationRoute,
              !route.hostId.isEmpty,
              !route.sessionId.isEmpty
        else { return }
        let text = draftText
        draftSaveTask?.cancel()
        draftSaveTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(300))
            guard !Task.isCancelled, let self else { return }
            guard self.conversationRoute == route else { return }
            if text.isEmpty {
                await self.dispatchBestEffort(.clearDraft(session: route))
            } else {
                await self.dispatchBestEffort(.saveDraft(session: route, text: text))
            }
        }
    }

    private func pendingDraftFlush(nextHostId: String?, nextSessionId: String?) -> AppAction? {
        guard let route = conversationRoute,
              !route.hostId.isEmpty,
              !route.sessionId.isEmpty
        else { return nil }
        let hostId = route.hostId
        let sessionId = route.sessionId
        if hostId == nextHostId && sessionId == nextSessionId { return nil }
        let text = draftText
        return text.isEmpty
            ? .clearDraft(session: route)
            : .saveDraft(session: route, text: text)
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
        await dispatchBestEffort(action)
    }

    /// Send the current draft with an explicit delivery choice. The choice is
    /// policy input from Core's capability projection, never re-derived here.
    func send(delivery: AppDeliveryChoice) async {
        let text = draftText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        let hostId = openHostId
        let sessionId = openSessionId
        let sendingKey = Self.conversationScopeKey(hostId: hostId, sessionId: sessionId)
        guard !sendingSessionKeys.contains(sendingKey) else { return }
        draftSaveTask?.cancel()
        draftSaveTask = nil
        draftText = ""
        scrollToBottomNonce &+= 1
        sendingSessionKeys.insert(sendingKey)
        conversationActionError = nil
        defer { sendingSessionKeys.remove(sendingKey) }
        var target: ScopedConversationTarget?
        do {
            let resolved = try conversationTarget(hostId: hostId, sessionId: sessionId)
            target = resolved
            try await dispatch(.sendMessage(text: text, delivery: delivery), in: resolved)
            guard isCurrentScopedTarget(resolved) else { return }
            refresh(.conversation)
            refresh(.sessionList)
        } catch {
            let fallbackTarget = target ?? failedSendTarget(
                hostId: hostId,
                sessionId: sessionId
            )
            let hasLocalBubble = conversation?.timeline.contains(where: { item in
                item.state == .failed || item.state == .pending || item.state == .uncertain
            }) ?? false
            await restoreFailedSendDraft(
                text,
                target: fallbackTarget,
                hasLocalBubble: hasLocalBubble
            )
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            refresh(.conversation)
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func interruptTurn() async {
        guard conversation?.composer.interrupting != true else { return }
        conversationActionError = nil
        let hostId = openHostId
        let sessionId = openSessionId
        var target: ScopedConversationTarget?
        do {
            let resolved = try conversationTarget(hostId: hostId, sessionId: sessionId)
            target = resolved
            try await dispatch(.interrupt, in: resolved)
            refresh(.conversation)
            refresh(.sessionList)
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            refresh(.conversation)
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func discardLocalItem(_ itemId: String) async {
        conversationActionError = nil
        let hostId = openHostId
        let sessionId = openSessionId
        var target: ScopedConversationTarget?
        do {
            let resolved = try conversationTarget(hostId: hostId, sessionId: sessionId)
            target = resolved
            try await dispatch(.discardLocalItem(itemId: itemId), in: resolved)
            refresh(.conversation)
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func resend(itemId: String? = nil, text: String) async {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        let hostId = openHostId
        let sessionId = openSessionId
        let sendingKey = Self.conversationScopeKey(hostId: hostId, sessionId: sessionId)
        guard !sendingSessionKeys.contains(sendingKey) else { return }
        let delivery: AppDeliveryChoice = if isConversationRunning {
            runningDelivery
        } else if conversation?.delivery.choices.contains(.send) == true {
            .send
        } else {
            conversation?.delivery.defaultChoice ?? effectiveDelivery
        }
        let queuedWhileRunning = isConversationRunning && delivery == .queue
        let itemToDiscard = itemId.flatMap { $0.isEmpty ? nil : $0 }
        sendingSessionKeys.insert(sendingKey)
        conversationActionError = nil
        defer { sendingSessionKeys.remove(sendingKey) }
        var target: ScopedConversationTarget?
        do {
            let resolved = try conversationTarget(hostId: hostId, sessionId: sessionId)
            target = resolved
            // Keep the failed bubble until the replacement send is accepted.
            // If the resend fails, Core may not create a new bubble (Queue
            // behind a running turn) or the target may have moved; discarding
            // first would lose the only copy of the text when the composer
            // already holds a different draft.
            try await dispatch(.sendMessage(text: trimmed, delivery: delivery), in: resolved)
            guard isCurrentScopedTarget(resolved) else { return }
            // A Queue resend does not reuse the failed timeline row, so remove
            // it only after Core proved the queued send was accepted. Accepted
            // in-place resends renamed/reused the row and a rejected/uncertain
            // outcome must keep it.
            if let itemToDiscard,
               queuedWhileRunning,
               conversation?.timeline.contains(where: {
                   $0.itemId == itemToDiscard && $0.state == .failed
               }) == true,
               let commandStatus = conversation?.command.status,
               commandStatus == .accepted || commandStatus == .settled
            {
                await dispatchBestEffort(.discardLocalItem(itemId: itemToDiscard), in: resolved)
            }
            refresh(.conversation)
            refresh(.sessionList)
        } catch {
            let fallbackTarget = target ?? failedSendTarget(
                hostId: hostId,
                sessionId: sessionId
            )
            let hasLocalBubble = conversation?.timeline.contains(where: { item in
                item.state == .failed || item.state == .pending || item.state == .uncertain
            }) ?? false
            await restoreFailedSendDraft(
                trimmed,
                target: fallbackTarget,
                hasLocalBubble: hasLocalBubble
            )
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            refresh(.conversation)
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func recoverCurrentSend(operationId: String? = nil) async {
        conversationActionError = nil
        let hostId = openHostId
        let sessionId = openSessionId
        var target: ScopedConversationTarget?
        do {
            let resolved = try conversationTarget(hostId: hostId, sessionId: sessionId)
            target = resolved
            if let operationId, !operationId.isEmpty {
                try await dispatch(.recoverRetainedSend(operationId: operationId, follow: true), in: resolved)
            } else {
                try await dispatch(.recoverSend, in: resolved)
            }
            refresh(.conversation)
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func loadOlderHistory() async {
        conversationActionError = nil
        let hostId = openHostId
        let sessionId = openSessionId
        var target: ScopedConversationTarget?
        do {
            let resolved = try conversationTarget(hostId: hostId, sessionId: sessionId)
            target = resolved
            try await dispatch(.loadOlderHistory, in: resolved)
            refresh(.conversation)
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func resolveApproval(id: String, allow: Bool) async {
        guard !resolvingApprovalIds.contains(id) else { return }
        resolvingApprovalIds.insert(id)
        conversationActionError = nil
        let hostId = openHostId
        let sessionId = openSessionId
        var target: ScopedConversationTarget?
        defer { resolvingApprovalIds.remove(id) }
        do {
            let resolved = try conversationTarget(hostId: hostId, sessionId: sessionId)
            target = resolved
            try await dispatch(allow ? .approve(approvalId: id) : .reject(approvalId: id), in: resolved)
            refresh(.conversation)
            refresh(.sessionList)
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            refresh(.conversation)
            refresh(.sessionList)
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func answerQuestions(batchId: String, answers: [QuestionAnswerInput]) async {
        guard !submittingQuestionBatchIds.contains(batchId) else { return }
        submittingQuestionBatchIds.insert(batchId)
        conversationActionError = nil
        let hostId = openHostId
        let sessionId = openSessionId
        var target: ScopedConversationTarget?
        defer { submittingQuestionBatchIds.remove(batchId) }
        do {
            let resolved = try conversationTarget(hostId: hostId, sessionId: sessionId)
            target = resolved
            try await dispatch(.answerQuestions(batchId: batchId, answers: answers), in: resolved)
            refresh(.conversation)
            refresh(.sessionList)
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            refresh(.conversation)
            refresh(.sessionList)
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func cancelQuestion(batchId: String) async {
        guard !submittingQuestionBatchIds.contains(batchId) else { return }
        submittingQuestionBatchIds.insert(batchId)
        conversationActionError = nil
        let hostId = openHostId
        let sessionId = openSessionId
        var target: ScopedConversationTarget?
        defer { submittingQuestionBatchIds.remove(batchId) }
        do {
            let resolved = try conversationTarget(hostId: hostId, sessionId: sessionId)
            target = resolved
            try await dispatch(.cancelQuestion(batchId: batchId), in: resolved)
            refresh(.conversation)
            refresh(.sessionList)
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            refresh(.conversation)
            refresh(.sessionList)
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func performQueueAction(itemId: String, action: QueueItemAction, text: String? = nil) async {
        conversationActionError = nil
        let hostId = openHostId
        let sessionId = openSessionId
        var target: ScopedConversationTarget?
        do {
            let resolved = try conversationTarget(hostId: hostId, sessionId: sessionId)
            target = resolved
            try await dispatch(.queueAction(itemId: itemId, action: action, text: text), in: resolved)
            refresh(.conversation)
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            conversationActionError = Self.errorKey(for: error)
        }
    }
}
