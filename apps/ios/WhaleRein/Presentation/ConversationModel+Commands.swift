// Conversation commands behaviour, split out of the model file.

import Foundation

@MainActor
extension ConversationModel {
    // MARK: - Commands

    /// Keep the original draft recoverable until its receipt settles, while
    /// the matching edit is represented by its outgoing bubble.
    var composerDraft: String {
        let isRepresented = optimisticMessages.values.contains {
            $0.draftEditID == draftEditID && $0.displayStatus != .failed
        }
        return isRepresented ? "" : draft
    }

    func send() async {
        let text = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let capabilities, capabilities.supportsSending, !text.isEmpty, inFlightSend == nil,
              pendingSubmission == nil, !watchEnded else { return }
        let command = PendingCommand(
            id: UUID().uuidString,
            kind: .send(text: text),
            submittedAt: now()
        )
        // Resolve the delivery mode before claiming the submission: an
        // unsupported mode is rejected locally and must not block the composer.
        let choice: DeliveryChoice
        do {
            choice = try DeliveryPolicy.resolve(delivery, for: capabilities)
        } catch {
            let code = (error as? SessionServiceError)?.code ?? .internalError
            state = ConversationReduce.reduce(state, .commandErrorRaised(code))
            appendPendingSend(command, text: text, queuedBehindRun: false)
            failPendingSend(localID: "local-\(command.id)")
            reportFatalIfNeeded(code)
            return
        }
        let submissionEpoch = authoritativeRunEpoch
        let submittedEditID = draftEditID
        let submittedDraft = draft
        state = ConversationReduce.reduce(state, .sendSubmitted(command))
        appendPendingSend(command, text: text, queuedBehindRun: choice == .queue && capabilities.running)
        let draftSubmission: DraftService.Submission?
        if let lease = draftLease {
            draftSubmission = await drafts.beginSubmission(lease, text: submittedDraft, editID: submittedEditID)
        } else {
            draftSubmission = nil
        }
        do {
            var receipt = try await service.send(
                hostId: hostId,
                sessionId: sessionId,
                text: text,
                delivery: choice
            )
            // The submission settled: release the gate even though an uncertain
            // receipt continues to block Send until reconciliation.
            if let early = takeEarlyCommandStatus(for: receipt.commandId) {
                receipt.status = preferredStatus(early.status, over: receipt.status)
                receipt.messageId = receipt.messageId ?? early.messageId
                receipt.deliveryId = receipt.deliveryId ?? early.deliveryId
            }
            if isClosed {
                let localID = "local-\(command.id)"
                settlePendingSend(localID: localID, receipt: receipt)
                outgoingStore?.updateClosedSend(
                    scope: outgoingScope, localID: localID,
                    submission: optimisticMessages[localID], receipt: receipt
                )
                if receipt.status == .accepted || receipt.status == .confirmed {
                    await settleSubmittedDraft(draftSubmission)
                }
                return
            }
            state.lastCommandKind = command.kind
            // A rejected send was definitively not accepted, so it has no
            // retained operation to recover and must not become the identity a
            // later relaunch tries to resolve.
            let admitted = receipt.status != .rejected && receipt.status != .cancelled
            lastSendOperationId = admitted ? receipt.requestId : nil
            operationResult = nil
            operationErrorKey = nil
            operationReadErrorKey = nil
            if receipt.status == .uncertain {
                state = ConversationReduce.reduce(state, .sendUncertain(command, receipt))
                inFlightDraftSubmission = draftSubmission
            } else {
                state = ConversationReduce.reduce(state, .commandSettled(command, receipt))
                inFlightDraftSubmission = nil
            }
            if receipt.status == .accepted || receipt.status == .confirmed {
                hideSubmittedDraft(editID: submittedEditID)
            }
            settlePendingSend(command, receipt: receipt)
            if admitted, submissionEpoch == authoritativeRunEpoch,
               choice == .send || (choice == .queue && !capabilities.running) {
                // An idle native-queue submission starts the turn; a running
                // queue submission leaves the current run untouched.
                updateCapabilities(running: true)
            }
            if receipt.status == .uncertain {
                // Keep the current draft (which may already be a newer message)
                // until the original request is reconciled.
                await persistDraftNow()
            } else if admitted {
                await settleSubmittedDraft(draftSubmission)
            }
        } catch {
            let localID = "local-\(command.id)"
            failPendingSend(localID: localID)
            if isClosed {
                outgoingStore?.updateClosedSend(
                    scope: outgoingScope, localID: localID,
                    submission: optimisticMessages[localID], receipt: nil
                )
                return
            }
            // A definite failure releases the gate so the same intent can be
            // retried; a late settlement of the failed command cannot re-arm it.
            let code = (error as? SessionServiceError)?.code ?? .internalError
            state = ConversationReduce.reduce(state, .sendRejected(command, code))
            reportFatalIfNeeded(code)
        }
    }

    func stopRun() async {
        guard canStop else { return }
        // Capture the authoritative run this Stop was requested for. If a newer
        // run becomes authoritative before a late confirmation arrives, that
        // confirmation must settle this operation without clearing the new run.
        let submissionEpoch = authoritativeRunEpoch
        let command = PendingCommand(
            id: UUID().uuidString,
            kind: .stop,
            submittedAt: now()
        )
        state = ConversationReduce.reduce(state, .stopSubmitted(command))
        do {
            var receipt = try await service.stop(hostId: hostId, sessionId: sessionId)
            // The submission settled; an accepted or uncertain Stop remains
            // pending through `pendingStop` until the Host reconciles it.
            if let early = takeEarlyCommandStatus(for: receipt.commandId) {
                receipt.status = preferredStatus(early.status, over: receipt.status)
                receipt.messageId = receipt.messageId ?? early.messageId
                receipt.deliveryId = receipt.deliveryId ?? early.deliveryId
            }
            state = ConversationReduce.reduce(state, .commandSettled(command, receipt))
            applyStopReceipt(receipt, submissionEpoch: submissionEpoch)
            if receipt.status == .confirmed {
                // Interrupt is a current-turn control; the queue stays visible
                // and is refreshed from the source after the turn settles.
                await queue.refresh()
            }
        } catch {
            // A definite failure releases the gate so Stop can be retried. A
            // late settlement for the failed command is only remembered as an
            // early status and never resurrects this cleared intent.
            let code = (error as? SessionServiceError)?.code ?? .internalError
            state = ConversationReduce.reduce(state, .stopRejected(command, code))
            reportFatalIfNeeded(code)
        }
    }
}
