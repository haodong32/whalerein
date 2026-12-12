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

    var canSendDraft: Bool {
        guard let conv = conversation else { return false }
        return conv.composer.canSend
            && !draftText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !isSending
            && !conv.watch.ended
            && !conv.watch.reconnecting
            && hostStatus(for: openHostId, fallbackOnline: true).isOnline
    }

    var isConversationRunning: Bool {
        if conversation?.queue?.running == true { return true }
        return conversation?.composer.canInterrupt == true
    }

    func agentName(forRow row: SessionRow?) -> String? {
        guard let row, let id = row.agentId else { return nil }
        return sessionAgents.first(where: { $0.agentId == id })?.name
    }

    func attachmentTransfer(for ref: String) -> AttachmentTransfer? {
        attachments?.transfers.first(where: { $0.attachmentRef == ref })
    }

    func toggleBlockExpansion(_ blockId: String) {
        if expandedBlockIds.contains(blockId) {
            expandedBlockIds.remove(blockId)
        } else {
            expandedBlockIds.insert(blockId)
        }
    }

    func openConversation(hostId: String, sessionId: String, title: String) async {
        openSessionTitle = title
        resetLivePreview()
        expandedBlockIds.removeAll()
        conversationActionError = nil
        let ref = SessionRef(hostId: hostId, sessionId: sessionId)
        do {
            try await dispatch(.openConversation(session: ref))
            refresh(.conversation)
            try? await dispatch(.loadDraft(session: ref))
            refresh(.conversation)
            draftText = conversation?.draft ?? ""
            selectedDelivery = conversation?.delivery.selected ?? conversation?.delivery.defaultChoice
        } catch {
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func closeConversation() {
        resetLivePreview()
        let hostId = openHostId
        let sessionId = openSessionId
        let text = draftText
        if !hostId.isEmpty, !sessionId.isEmpty {
            let ref = SessionRef(hostId: hostId, sessionId: sessionId)
            if text.isEmpty {
                dispatchIgnoringFailure(.clearDraft(session: ref))
            } else {
                dispatchIgnoringFailure(.saveDraft(session: ref, text: text))
            }
        }
        dispatchIgnoringFailure(.closeConversation)
    }

    func saveDraftDebounced() {
        let hostId = openHostId
        let sessionId = openSessionId
        guard !hostId.isEmpty, !sessionId.isEmpty else { return }
        let ref = SessionRef(hostId: hostId, sessionId: sessionId)
        let text = draftText
        if text.isEmpty {
            dispatchIgnoringFailure(.clearDraft(session: ref))
        } else {
            dispatchIgnoringFailure(.saveDraft(session: ref, text: text))
        }
    }

    func sendDraft() async {
        await send(delivery: effectiveDelivery)
    }

    /// Send the current draft with an explicit delivery choice. The choice is
    /// policy input from Core's capability projection, never re-derived here.
    func send(delivery: AppDeliveryChoice) async {
        let text = draftText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty, !isSending else { return }
        isSending = true
        conversationActionError = nil
        defer { isSending = false }
        do {
            try await dispatch(.sendMessage(text: text, delivery: delivery))
            draftText = ""
            refresh(.conversation)
        } catch {
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func interruptTurn() async {
        conversationActionError = nil
        do {
            try await dispatch(.interrupt)
            refresh(.conversation)
        } catch {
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

    func resend(text: String) async {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !isSending else { return }
        isSending = true
        conversationActionError = nil
        defer { isSending = false }
        do {
            try await dispatch(.sendMessage(text: trimmed, delivery: effectiveDelivery))
            refresh(.conversation)
        } catch {
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func recoverCurrentSend() async {
        do {
            try await dispatch(.recoverSend)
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
        } catch {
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
        } catch {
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
