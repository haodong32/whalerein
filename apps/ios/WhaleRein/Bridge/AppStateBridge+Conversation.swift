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
            throw ShellError(.notOpen)
        }
        guard openHostId == hostId, openSessionId == sessionId else {
            throw ShellError(.notOpen)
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
            throw ShellError(.notOpen)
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
            throw ShellError(.notOpen)
        }
        return target
    }

    /// Captures Core's current open conversation target (session + generation)
    /// before an async shell operation (such as staging a picked attachment),
    /// so Core can fence the resulting scoped dispatch against session switches
    /// or reopens.
    func captureConversationTarget(
        hostId: String,
        sessionId: String
    ) -> ScopedConversationTarget? {
        try? conversationTarget(hostId: hostId, sessionId: sessionId)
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

    /// Look a transfer up by the stable Host content key. Inline images address
    /// transfers this way because one content key can back several occurrences.
    func attachmentTransfer(for session: SessionRef, cacheKey: String) -> AttachmentTransfer? {
        guard !cacheKey.isEmpty else { return nil }
        return attachments?.transfers.first {
            $0.session == session && $0.cacheKey == cacheKey
        }
    }

    /// Idempotent prefetch/ensure for one inline attachment. Core applies the
    /// network-tier budget for automatic requests and no-ops for cached bytes.
    func ensureAttachmentCached(
        session: SessionRef,
        attachmentRef: String,
        cacheKey: String,
        mediaType: String,
        name: String,
        size: UInt64,
        networkTier: NetworkTier,
        manual: Bool
    ) {
        dispatchIgnoringFailure(.ensureAttachmentCached(
            session: session,
            cacheKey: cacheKey,
            attachmentRef: attachmentRef,
            mediaType: mediaType,
            name: name,
            size: size,
            networkTier: networkTier,
            manual: manual
        ))
    }

    /// Drop a queued automatic prefetch after the image left the viewport.
    func cancelQueuedAutoAttachment(session: SessionRef, cacheKey: String) {
        guard !cacheKey.isEmpty else { return }
        dispatchIgnoringFailure(.cancelQueuedAutoAttachment(
            session: session,
            cacheKey: cacheKey
        ))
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
        let ref = SessionRef(hostId: hostId, sessionId: sessionId)
        // One open per target at a time. A second request issued before Core's
        // first push lands (a double tap, or the row's selection and its tap
        // gesture both routing) would dispatch OpenConversation again: Core
        // clears the timeline, the transcript flashes its loading state, the
        // draft loads twice and a send racing the reopen is rejected `not_open`.
        // The marker is cleared when the open settles, so a failed open can
        // still be retried.
        if conversationRoute == ref,
           let inFlight = conversationLifecycleTask,
           !inFlight.isCancelled {
            // Re-selecting the in-flight target still refreshes the chrome a
            // paused or reconnecting page may have left stale.
            openSessionTitle = title
            conversationActionError = nil
            return inFlight
        }
        draftSaveTask?.cancel()
        draftSaveTask = nil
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
        lifecycleEpoch &+= 1
        let generation = conversationGeneration
        let epoch = lifecycleEpoch
        let previous = conversationLifecycleTask
        previous?.cancel()
        let task = Task { [weak self] in
            // Release the in-flight marker on every exit, including a failed
            // open, so a later tap can retry it. A newer lifecycle action (a
            // pause or reconnect, which keep Core's open generation) bumped the
            // epoch and owns the marker, so it is left alone.
            defer {
                if let self, self.lifecycleEpoch == epoch {
                    self.conversationLifecycleTask = nil
                }
            }
            // Let any in-flight close finish before opening the replacement so
            // a stale CloseConversation can never race ahead of or abort OpenConversation.
            await previous?.value
            guard let self, !Task.isCancelled, self.conversationGeneration == generation else { return }
            do {
                try await self.dispatch(.openConversation(session: ref))
            } catch {
                if self.conversationGeneration == generation {
                    self.conversationActionError = error.coreErrorCode.errorKey
                }
            }
            guard !Task.isCancelled, self.conversationGeneration == generation else { return }
            await self.dispatchBestEffort(.loadDraft(session: ref))
            guard self.conversationGeneration == generation,
                  self.openHostId == hostId,
                  self.openSessionId == sessionId
            else { return }
            if self.draftText.isEmpty {
                self.draftText = self.conversation?.draft ?? ""
            }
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
        lifecycleEpoch &+= 1
        let epoch = lifecycleEpoch
        let previous = conversationLifecycleTask
        let task = Task { [weak self] in
            // The pause owns the marker only until it finishes; leaving a finished
            // task in the slot would make the next open believe an open is still in
            // flight and silently do nothing.
            defer {
                if let self, self.lifecycleEpoch == epoch {
                    self.conversationLifecycleTask = nil
                }
            }
            // Wait for (never cancel) the in-flight lifecycle action: the pause
            // must observe its settled conversation before stopping the watch.
            await previous?.value
            guard let self, !Task.isCancelled else { return }
            await self.flushCurrentDraftAndWait(nextHostId: nil, nextSessionId: nil)
            guard !Task.isCancelled else { return }
            await self.dispatchBestEffort(.pauseConversation)
        }
        conversationLifecycleTask = task
        await task.value
    }

    func reconnectConversation() async {
        conversationActionError = nil
        lifecycleEpoch &+= 1
        let hostId = openHostId
        let sessionId = openSessionId
        let route = conversationRoute
        let generation = conversation?.generation
        let epoch = lifecycleEpoch
        let previous = conversationLifecycleTask
        let task = Task { [weak self] in
            defer {
                if let self, self.lifecycleEpoch == epoch {
                    self.conversationLifecycleTask = nil
                }
            }
            await previous?.value
            guard let self, !Task.isCancelled else { return }
            do {
                try await self.dispatch(.reconnectConversation)
            } catch {
                guard self.openHostId == hostId,
                      self.openSessionId == sessionId,
                      self.conversation?.generation == generation,
                      self.conversationRoute == route
                else { return }
                self.conversationActionError = error.coreErrorCode.errorKey
            }
        }
        conversationLifecycleTask = task
        await task.value
    }

    func closeConversation() {
        draftSaveTask?.cancel()
        draftSaveTask = nil
        resetLivePreview()
        let pendingDraft = pendingDraftFlush(nextHostId: nil, nextSessionId: nil)
        conversationRoute = nil
        pendingSessionFocus = nil
        draftText = ""
        conversationGeneration &+= 1
        lifecycleEpoch &+= 1
        let generation = conversationGeneration
        let epoch = lifecycleEpoch
        let previous = conversationLifecycleTask
        previous?.cancel()
        conversationLifecycleTask = Task { [weak self] in
            defer {
                if let self, self.lifecycleEpoch == epoch {
                    self.conversationLifecycleTask = nil
                }
            }
            // Serialize behind any in-flight open so an already-launched
            // OpenConversation cannot run after CloseConversation and resurrect the session.
            await previous?.value
            guard let self else { return }
            // Persist the closing draft before the generation guard. The text
            // belongs to the session being left, so a newer open that supersedes
            // this close must not take the user's typing with it; the open path
            // only flushes the route it can still see, and this close already
            // cleared it.
            if let pendingDraft {
                await self.dispatchBestEffort(pendingDraft)
            }
            guard self.conversationGeneration == generation else { return }
            await self.dispatchBestEffort(.closeConversation)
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
        if text.isEmpty && isSending(hostId: hostId, sessionId: sessionId) {
            return nil
        }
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
    ///
    /// Core owns failed-send draft recovery (quota errors, rejected Queue sends
    /// without a local bubble, and failures after navigating away). Resolving
    /// the scoped target before clearing `draftText` guarantees a pre-dispatch
    /// rejection never loses what the user typed.
    func send(delivery: AppDeliveryChoice) async {
        let text = draftText.trimmingCharacters(in: .whitespacesAndNewlines)
        let hasAttachments = !composerDraftItems.isEmpty
        guard !text.isEmpty || hasAttachments else { return }
        let hostId = openHostId
        let sessionId = openSessionId
        let sendingKey = Self.conversationScopeKey(hostId: hostId, sessionId: sessionId)
        guard !sendingSessionKeys.contains(sendingKey) else { return }
        let resolved: ScopedConversationTarget
        do {
            resolved = try conversationTarget(hostId: hostId, sessionId: sessionId)
        } catch {
            if !hostId.isEmpty, !sessionId.isEmpty, !routeMatches(hostId: hostId, sessionId: sessionId) {
                draftSaveTask?.cancel()
                draftSaveTask = nil
                draftText = ""
                // The composer route moved past the conversation snapshot this
                // send was captured from, so the send is rejected `not_open`
                // before dispatch. Persist the captured text for the old route
                // unconditionally instead of consulting `readDraft`: an older
                // persisted draft may already exist, and skipping the save
                // would drop the newer text and leave that older draft behind.
                // Core's revisioned `SaveDraft` is latest-wins for a
                // non-current session and preserves its attachment metadata,
                // so saving plain text here cannot erase existing chips.
                await dispatchBestEffort(
                    .saveDraft(session: SessionRef(hostId: hostId, sessionId: sessionId), text: text)
                )
            }
            guard shouldSurfaceActionError(hostId: hostId, sessionId: sessionId, target: nil) else {
                return
            }
            conversationActionError = error.coreErrorCode.errorKey
            return
        }
        draftSaveTask?.cancel()
        draftSaveTask = nil
        draftText = ""
        scrollToBottomNonce &+= 1
        sendingSessionKeys.insert(sendingKey)
        conversationActionError = nil
        defer { sendingSessionKeys.remove(sendingKey) }
        do {
            try await dispatch(.sendMessage(text: text, delivery: delivery), in: resolved)
            guard isCurrentScopedTarget(resolved) else { return }
            // A confirmed submission is the first user action that justifies the
            // one-time notification permission prompt; cold launch never asks.
            onInstructionSent?()
        } catch {
            guard isCurrentScopedTarget(resolved) else { return }
            if draftText.isEmpty, let restored = conversation?.draft, !restored.isEmpty {
                draftText = restored
            }
            conversationActionError = error.coreErrorCode.errorKey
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
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            conversationActionError = error.coreErrorCode.errorKey
        }
    }

    func discardLocalItem(_ itemId: String, restoreToDraft: Bool = false) async {
        conversationActionError = nil
        let hostId = openHostId
        let sessionId = openSessionId
        var target: ScopedConversationTarget?
        do {
            let resolved = try conversationTarget(hostId: hostId, sessionId: sessionId)
            target = resolved
            try await dispatch(
                .discardLocalItem(itemId: itemId, restoreToDraft: restoreToDraft),
                in: resolved
            )
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            conversationActionError = error.coreErrorCode.errorKey
        }
    }

    /// Resend one failed submission.
    ///
    /// Core owns the whole rule: it picks the delivery mode (running policy or
    /// idle policy), replaces the failed row only after a queued send is
    /// accepted, and restores the text as the draft when the resend fails. The
    /// shell forwards the intent and surfaces a failure that still belongs to
    /// the visible conversation. `sendingSessionKeys` stays as the UI's
    /// in-flight guard so a double tap cannot submit twice.
    func resend(itemId: String? = nil, text: String) async {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        let item = itemId.flatMap { $0.isEmpty ? nil : $0 }
        guard !trimmed.isEmpty || item != nil else { return }
        let hostId = openHostId
        let sessionId = openSessionId
        let sendingKey = Self.conversationScopeKey(hostId: hostId, sessionId: sessionId)
        guard !sendingSessionKeys.contains(sendingKey) else { return }
        sendingSessionKeys.insert(sendingKey)
        conversationActionError = nil
        defer { sendingSessionKeys.remove(sendingKey) }
        var target: ScopedConversationTarget?
        do {
            let resolved = try conversationTarget(hostId: hostId, sessionId: sessionId)
            target = resolved
            try await dispatch(.resendMessage(text: trimmed, itemId: item), in: resolved)
            guard isCurrentScopedTarget(resolved) else { return }
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            conversationActionError = error.coreErrorCode.errorKey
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
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            conversationActionError = error.coreErrorCode.errorKey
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
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            conversationActionError = error.coreErrorCode.errorKey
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
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            conversationActionError = error.coreErrorCode.errorKey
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
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            conversationActionError = error.coreErrorCode.errorKey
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
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            conversationActionError = error.coreErrorCode.errorKey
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
        } catch {
            guard shouldSurfaceActionError(
                hostId: hostId,
                sessionId: sessionId,
                target: target
            ) else { return }
            conversationActionError = error.coreErrorCode.errorKey
        }
    }
}
