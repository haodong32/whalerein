// Conversation internals behaviour, split out of the model file.

import Foundation
import WhaleReinMobile

struct ConversationScrollRequest: Equatable, Sendable {
    let id: Int
    let animated: Bool
}

@MainActor
extension ConversationModel {
    // MARK: - UI state

    /// Internal rendering fallback; mutations check `capabilities` directly.
    var activeCapabilities: SessionCapabilities { state.activeCapabilities }

    func toggleExpansion(_ blockId: String) {
        if expandedBlockIds.contains(blockId) {
            expandedBlockIds.remove(blockId)
        } else {
            expandedBlockIds.insert(blockId)
        }
    }

    func selectDelivery(_ choice: DeliveryChoice) {
        guard DeliveryModes.isSupported(choice, for: activeCapabilities) else { return }
        delivery = choice
    }

    func draftChanged() {
        guard let lease = draftLease else { return }
        draftSaveTask?.cancel()
        let text = draft
        let editID = draftEditID
        draftSaveTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(120))
            guard !Task.isCancelled, let self else { return }
            do {
                try await self.drafts.setAndFlush(lease, text: text, editID: editID)
                guard !Task.isCancelled else { return }
                self.draftPersistenceErrorKey = nil
            } catch {
                guard !Task.isCancelled else { return }
                self.draftPersistenceErrorKey = .errorDraftUnavailable
            }
        }
    }

    func persistDraftNow() async {
        let pending = draftSaveTask
        pending?.cancel()
        draftSaveTask = nil
        _ = await pending?.value
        guard let lease = draftLease else { return }
        do {
            try await drafts.setAndFlush(lease, text: draft, editID: draftEditID)
            draftPersistenceErrorKey = nil
        } catch {
            // The typed text stays in memory; only its restart durability is
            // uncertain, which the view reports from this key.
            draftPersistenceErrorKey = .errorDraftUnavailable
        }
    }

    func updateScroll(isAtLatest: Bool) {
        guard scroll.isAtLatest != isAtLatest else { return }
        scroll.update(isAtLatest: isAtLatest)
    }

    func noteTopVisibleMessage(_ messageId: String?) {
        guard !scroll.isAtLatest, scroll.anchorMessageId != messageId else { return }
        scroll.noteTopVisibleMessage(messageId)
    }

    func jumpToLatest() {
        scroll.jumpToLatest()
        requestScroll(animated: true)
    }

    // MARK: - Internals

    func presentationID(for messageID: String) -> String {
        committedPresentationIDs[messageID] ?? messageID
    }

    func appendPendingSend(_ command: PendingCommand, text: String, queuedBehindRun: Bool) {
        if let retry = state.messages.last(where: {
            guard let previous = optimisticMessages[$0.messageId] else { return false }
            return previous.displayStatus == .failed && previous.draftEditID == draftEditID
        }) {
            removePendingSend(localID: retry.messageId)
        }
        let messageID = "local-\(command.id)"
        optimisticMessages[messageID] = OptimisticMessage(
            queuedBehindRun: queuedBehindRun, draftEditID: draftEditID
        )
        state.messages.append(
            ConversationMessage(
                messageId: messageID,
                role: .user,
                blocks: [
                    ConversationBlock(blockId: "\(messageID)-block-0", kind: .text, text: text)
                ],
                createdAtUnixMs: Int64(command.submittedAt.timeIntervalSince1970 * 1000),
                deliveryId: nil
            )
        )
        scroll.markLayoutChange()
        _ = scroll.recordIncoming(isOwnMessage: true)
    }

    func settlePendingSend(_ command: PendingCommand, receipt: CommandReceipt) {
        settlePendingSend(localID: "local-\(command.id)", receipt: receipt)
    }

    func settlePendingSend(localID: String, receipt: CommandReceipt) {
        guard var pending = optimisticMessages[localID] else { return }
        pending.commandId = receipt.commandId
        pending.committedMessageId = receipt.messageId ?? pending.committedMessageId
        pending.deliveryId = receipt.deliveryId ?? pending.deliveryId
        switch receipt.status {
        case .rejected, .cancelled: pending.displayStatus = .failed
        case .uncertain: pending.displayStatus = .uncertain
        case .accepted, .confirmed: pending.displayStatus = .sent
        }
        if messages.contains(where: { $0.role == .user && pending.matches($0) }) {
            removePendingSend(localID: localID)
        } else {
            optimisticMessages[localID] = pending
        }
    }

    func failPendingSend(localID: String) {
        guard var pending = optimisticMessages[localID] else { return }
        pending.displayStatus = .failed
        optimisticMessages[localID] = pending
    }

    func removePendingSend(_ command: PendingCommand) {
        removePendingSend(localID: "local-\(command.id)")
    }

    func removePendingSend(localID: String) {
        optimisticMessages.removeValue(forKey: localID)
        state.messages.removeAll { $0.messageId == localID }
        scroll.markLayoutChange()
    }

    /// A committed echo inherits the pending presentation identity only when
    /// a receipt explicitly associated it with this send.
    @discardableResult
    func resolveEcho(_ message: ConversationMessage) -> Int? {
        guard message.role == .user, let index = messages.firstIndex(where: {
            optimisticMessages[$0.messageId]?.matches(message) == true
        }) else { return nil }
        let local = state.messages.remove(at: index)
        let pending = optimisticMessages.removeValue(forKey: local.messageId)
        committedPresentationIDs[message.messageId] = local.messageId
        scroll.markLayoutChange()
        return pending?.preservesPosition == true ? index : nil
    }

    /// Settles the original uncertain command and, on success, its draft.
    @discardableResult
    func settleUncertainCommand(with receipt: CommandReceipt) -> Task<Void, Never>? {
        guard case .uncertain(let command, let inFlight) = state.lifecycle,
              inFlight.commandId == receipt.commandId else { return nil }
        if receipt.status == .uncertain {
            state.lastReceipt = receipt
            settlePendingSend(command, receipt: receipt)
            return nil
        }
        state.settle(command, receipt: receipt)
        settlePendingSend(command, receipt: receipt)
        let submission = inFlightDraftSubmission
        inFlightDraftSubmission = nil
        guard let submission, receipt.status == .confirmed || receipt.status == .accepted else { return nil }
        hideSubmittedDraft(editID: submission.editID)
        return Task { await settleSubmittedDraft(submission) }
    }

    func hideSubmittedDraft(editID: UUID) {
        guard !isClosed, draftEditID == editID else { return }
        // Storage still uses the original edit ID until it acknowledges
        // the clear. A new edit gets a different ID and survives it.
        draftSaveTask?.cancel()
        draftSaveTask = nil
        draft = ""
        draftEditID = editID
    }

    func settleSubmittedDraft(_ submission: DraftService.Submission?) async {
        guard let submission else { return }
        if isClosed {
            await closeDraftFlushTask?.value
        } else if draftEditID != submission.editID {
            await persistDraftNow()
        }
        // The coordinator reports a storage failure to the current owner.
        try? await drafts.clearSubmitted(submission)
    }

    func applySubmittedDraftClear(editID: UUID, persisted: Bool) {
        guard !isClosed else { return }
        if draftLease == nil, persisted {
            clearedDraftBeforeRestore = editID
        }
        guard draftEditID == editID else { return }
        draftSaveTask?.cancel()
        draftSaveTask = nil
        draft = ""
        draftPersistenceErrorKey = persisted ? nil : .errorDraftUnavailable
    }

    func updateCapabilities(running: Bool) {
        var next = activeCapabilities
        next.running = running
        applyCapabilities(next)
    }

    func applyCapabilities(_ next: SessionCapabilities) {
        let wasRunning = activeCapabilities.running
        state.applyLoadedCapabilities(next)
        queue.applyCapabilities(next)
        let options = DeliveryModes.choices(for: activeCapabilities)
        // A run-state change returns the affordance to the ordinary queue
        // default. An explicit choice otherwise persists while it is supported.
        if !options.contains(delivery) || activeCapabilities.running != wasRunning {
            delivery = DeliveryModes.defaultChoice(for: activeCapabilities) ?? .send
        }
        onStatusChange?()
    }

    // MARK: - Approval expiry clock

    func restartApprovalTimer(fastVerification: Bool = true) {
        stopApprovalTimer()
        // Visible rendering is paused for an inactive or shielded scene. A
        // pending expiry must not keep redrawing the covered screen; the timer
        // restarts when the scene becomes active again.
        guard !isRenderingPaused else { return }
        let pending = approvals.filter { $0.state == .pending }
        guard !pending.isEmpty else { return }
        let current = now()
        approvalClock = current
        let nextExpiry = pending.map(\.expiresAt).min() ?? current
        let remaining = nextExpiry.timeIntervalSince(current)
        let allTrusted = pending.allSatisfy { trustedPendingApprovalIds.contains($0.approvalId) }
        // When the local clock already says the request is expired but the Host
        // still reports it pending, verify with the Host once, then recheck at a
        // low frequency instead of spinning. Offline uses the slow path too.
        // Two different questions reach this timer:
        // - the local clock says the request is already past its expiry while
        //   the Host still reports it pending (a fast device clock); the Host
        //   is authoritative and this pass verifies rather than expires;
        // - the app observed the request valid and the clock has now reached
        //   its expiry; this pass expires the card locally even if a
        //   pending-only Host listing still returns it.
        let verifiesClockSkew =
            remaining <= 0 && fastVerification && connectivity.isOnline(hostId) && !allTrusted
        let delay: Duration
        if remaining > 0 {
            delay = .milliseconds(max(50, Int(remaining * 1000)))
        } else if verifiesClockSkew {
            delay = .milliseconds(250)
        } else {
            delay = .seconds(30)
        }
        approvalExpiryTask = Task { [weak self] in
            try? await Task.sleep(for: delay)
            guard let self, !Task.isCancelled else { return }
            self.approvalClock = self.now()
            self.approvalRefreshCount += 1
            await self.refreshApprovals(
                restartTimer: false,
                trustServerPending: verifiesClockSkew
            )
            self.restartApprovalTimer(fastVerification: false)
        }
    }

    func stopApprovalTimer() {
        approvalExpiryTask?.cancel()
        approvalExpiryTask = nil
    }

    func requestScroll(animated: Bool) {
        scrollRequestCounter += 1
        scrollRequest = ConversationScrollRequest(id: scrollRequestCounter, animated: animated)
    }
}
