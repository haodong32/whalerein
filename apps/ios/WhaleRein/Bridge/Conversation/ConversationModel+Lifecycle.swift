// Conversation lifecycle: start, suspend, resume, reconnect and close.
//
// Every conversation is driven by the shared Rust controller. `start`,
// `reconnectWatch` and `close` dispatch through `AppStateBridge`; there is no
// service-only observation path.

import Foundation
import WhaleReinMobile

@MainActor
extension ConversationModel {
    // MARK: - Lifecycle

    func start() async {
        guard !isClosed, !startInFlight, loadState != .loading, loadState != .loaded else { return }
        startInFlight = true
        defer { startInFlight = false }

        guard attachConversationBridge() else {
            state.failLoad(.integrationUnavailable)
            errorKey = L10nKey.errorKey(for: .integrationUnavailable)
            return
        }
        await startWithAppState()
    }

    func restoreConversationDraft(initialEditID: UUID) async {
        guard !isClosed else { return }
        // A composer edit or an accepted send while the claim is in flight owns
        // the text now. The stored draft is older than that action and must not
        // resurrect text the user already sent or replaced.
        do {
            let claim = try await drafts.claim(hostId: hostId, sessionId: sessionId) { [weak self] editID, persisted in
                self?.applySubmittedDraftClear(editID: editID, persisted: persisted)
            }
            if isClosed {
                // A close during this read can preserve a real first edit
                // only after the original lease confirms the slot was empty.
                if claim.text.isEmpty, !draft.isEmpty {
                    try await drafts.release(claim.lease, text: draft, editID: draftEditID)
                }
                return
            }
            draftLease = claim.lease
            if draft.isEmpty,
               draftEditID == initialEditID,
               clearedDraftBeforeRestore != claim.editID {
                draft = claim.text
                draftEditID = claim.editID
            } else {
                // Edits made before the lease existed could not be saved by
                // draftChanged(). Keep the latest edit, including a clear,
                // and persist it instead of restoring the older snapshot.
                await persistDraftNow()
            }
            clearedDraftBeforeRestore = nil
            draftLoadErrorKey = nil
        } catch {
            draftLoadErrorKey = .errorDraftUnavailable
        }
    }

    /// Stops visible rendering and clock-driven updates for a brief interruption.
    /// The shared observation, its cursor and the event subscription stay alive,
    /// so returning to active renders the current authorized view without a
    /// resubscription or an artificial offline state.
    func pauseForInactivity() {
        guard !isClosed, !isRenderingPaused else { return }
        isRenderingPaused = true
        stopApprovalTimer()
    }

    /// Restores rendering after a brief interruption. This transition performs
    /// no network work: the shared controller already delivered the latest
    /// authorized view.
    func resumeForInactivity() {
        guard !isClosed, isRenderingPaused, !isSuspended else { return }
        isRenderingPaused = false
        approvalClock = now()
        restartApprovalTimer()
    }

    /// True when the controller reported that the observation ended, so a
    /// foreground return must reconcile it once instead of presenting a dead
    /// conversation. The phase transition itself never sets this.
    var needsReconnectAfterInterruption: Bool {
        !isClosed && watchEnded
    }

    /// Persists the draft before an instance switch. Unlike a background entry
    /// this does not stop the observation or pause rendering, so a failed
    /// switch leaves the current conversation live.
    func flushDraftForInstanceSwitch() async {
        guard !isClosed else { return }
        await persistDraftNow()
    }

    /// Persists the draft and pauses observation for one actual background
    /// entry. The app-level controller observation stays alive, so the
    /// foreground resume renders from the controller's retained state without
    /// duplicating subscriptions. Repeated notifications are guarded here as
    /// well as by the ordered scene owner.
    func suspendForBackground() async {
        guard !isClosed, !isSuspended else { return }
        isSuspended = true
        isRenderingPaused = true
        await persistDraftNow()
        stopApprovalTimer()
    }

    /// One foreground resume for the selected, authorized session. The
    /// controller observation is reused; only an observation that ended on its
    /// own is reopened exactly once.
    func resumeAfterForeground() async {
        guard !isClosed, isSuspended else { return }
        isSuspended = false
        isRenderingPaused = false
        approvalClock = now()
        restartApprovalTimer()
        errorKey = nil
        if watchEnded {
            await reconnectWatch()
        } else {
            onReconnected?()
        }
    }

    /// Recovery path for an observation that ended on its own. The composer
    /// disables Send while ended and offers this reconnect action.
    func reconnectWatch() async {
        guard !isClosed, !isReconnecting, let appState else { return }
        invalidateHistoryTraversal()
        watchEnded = false
        errorKey = nil
        approvalClock = now()
        questions = .loading
        questionReview = nil
        questionErrorKey = nil
        preserveQuestionCancellation()
        isReconnecting = true
        defer { isReconnecting = false }
        try? await appState.dispatch(.closeConversation)
        try? await appState.dispatch(
            .openConversation(session: SessionRef(hostId: hostId, sessionId: sessionId))
        )
        onReconnected?()
    }

    func close() {
        guard !isClosed else { return }
        isClosed = true
        appState?.dispatchIgnoringFailure(.closeConversation)
        outgoingStore?.detach(self, rows: messages.compactMap { message in
            optimisticMessages[message.messageId].map {
                ConversationOutgoingStore.Row(message: message, submission: $0)
            }
        })
        history.traversal &+= 1
        attachments.cancelAll()
        stopApprovalTimer()
        draftSaveTask?.cancel()
        draftSaveTask = nil
        let text = draft
        let editID = draftEditID
        closeDraftFlushErrorKey = nil
        let lease = draftLease
        guard lease != nil || !text.isEmpty else {
            closeDraftFlushDidComplete = true
            return
        }
        let drafts = drafts
        let hostId = hostId
        let sessionId = sessionId
        closeDraftFlushDidComplete = false
        // The coordinator owns ordering and generation fencing. Releasing this
        // lease is a final save only while this conversation still owns the
        // session.
        closeDraftFlushTask = Task { [weak self] in
            do {
                if let lease {
                    try await drafts.release(lease, text: text, editID: editID)
                } else {
                    try await drafts.preserveFirstEdit(
                        hostId: hostId, sessionId: sessionId, text: text, editID: editID
                    )
                }
                self?.closeDraftFlushErrorKey = nil
            } catch {
                self?.closeDraftFlushErrorKey = .errorDraftUnavailable
            }
            self?.closeDraftFlushDidComplete = true
        }
    }
}