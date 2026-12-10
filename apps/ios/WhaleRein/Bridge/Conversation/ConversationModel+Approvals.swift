// Conversation approvals behaviour, split out of the model file.

import Foundation

@MainActor
extension ConversationModel {
    // MARK: - Approval review context

    /// Review facts the Host projected for this exact variant. Details are
    /// shown only while the call is still reviewable; terminal cards and
    /// projections the Host marked unavailable expose nothing.
    func approvalReview(_ approval: Approval) -> ApprovalReviewDetails? {
        guard let review = approval.review,
              review.availability != .unavailable else {
            return nil
        }
        switch approval.state {
        case .pending, .changed: return review
        default: return nil
        }
    }

    /// A pending approval stays allow-able even when the Host cannot describe
    /// every review fact. DSH 0.2.2-rc.1 projects only tool name, call id and
    /// reason, so requiring a complete projection would make real remote
    /// approval impossible. Allow still needs an actionable card (pending,
    /// unexpired, online, no decision in flight); the decision itself stays
    /// bound to the reviewed version/digest by `resolveApproval`, and the Host
    /// remains the authority on the device's approval right.
    func canAllowApproval(_ approval: Approval) -> Bool {
        isApprovalActionable(approval)
    }

    /// The limitation the card states alongside Allow, or `nil` when the
    /// reviewed context is complete.
    func approvalReviewLimitationKey(_ approval: Approval) -> L10nKey? {
        switch approval.state {
        case .pending, .changed:
            break
        default:
            return nil
        }
        guard let review = approval.review else { return .approvalReviewMissing }
        switch review.availability {
        case .complete: return review.isComplete ? nil : .approvalReviewIncomplete
        case .incomplete: return .approvalReviewIncomplete
        case .unavailable: return .approvalDetailsHidden
        }
    }

    // MARK: - Approvals

    func resolveApproval(_ approval: Approval, allow: Bool) async {
        await resolveApprovalThroughBridge(approval, allow: allow)
    }

    /// Read one approval's exact scoped state from the controller snapshot and
    /// update the card. A foreign or absent snapshot never leaves a stale card
    /// actionable.
    func refreshApprovalStatus(_ approval: Approval) async {
        guard approval.sessionId == sessionId else {
            approvalStatusRefresh[approval.approvalId] = .outOfScope
            return
        }
        approvalStatusRefresh[approval.approvalId] = .refreshing
        guard let view = appState?.conversation?.approvals.first(where: {
            $0.approvalId == approval.approvalId
        }) else {
            markApprovalUnavailable(approval.approvalId)
            approvalStatusRefresh[approval.approvalId] = .unavailable
            return
        }
        let exact = ConversationProjection.approval(from: view)
        guard exact.sessionId == sessionId else {
            approvalStatusRefresh[approval.approvalId] = .outOfScope
            return
        }
        if exact.state != .pending {
            applyServerApproval(exact)
            approvalStatusRefresh[approval.approvalId] = .resolved
        } else if exact.version != approval.version
            || exact.digestHex.caseInsensitiveCompare(approval.digestHex) != .orderedSame {
            applyServerApproval(exact)
            approvalStatusRefresh[approval.approvalId] = .changed
        } else {
            applyServerApproval(exact)
            approvalStatusRefresh[approval.approvalId] = .current
        }
    }

    /// Re-applies the controller's approval observation. The shared state
    /// machine owns validity; a still-pending approval missing from the
    /// snapshot is marked expired, and an unavailable session keeps its cards
    /// from remaining actionable (APPR-04/18/19).
    func refreshApprovals(
        restartTimer: Bool = true,
        trustServerPending: Bool = true
    ) async {
        guard let conversation = appState?.conversation else { return }
        let loaded = ConversationProjection.approvals(from: conversation.approvals)
        approvalClock = now()
        if trustServerPending {
            trustPendingApprovalsReportedByServer(loaded)
            mergeApprovals(loaded, missingPendingState: .expired)
        } else {
            // The local timer reached this request's expiry. A pending-only
            // Host listing must not revive it; a later terminal state still
            // wins on the next apply. Missing approvals merge as expired.
            let nowMs = approvalClock.timeIntervalSince1970 * 1000
            let current = loaded.filter {
                !($0.state == .pending && nowMs >= Double($0.expiresAtUnixMs))
            }
            mergeApprovals(current, missingPendingState: .expired)
        }
        if restartTimer {
            restartApprovalTimer()
        }
    }

    func applyServerApproval(_ approval: Approval) {
        guard approval.sessionId == sessionId else { return }
        if let index = approvals.firstIndex(where: { $0.approvalId == approval.approvalId }) {
            if shouldAccept(approval, over: approvals[index]) {
                state.approvals[index] = approval
            }
        } else {
            state.approvals.append(approval)
        }
    }

    func mergeApprovals(
        _ incoming: [Approval],
        missingPendingState: ApprovalState
    ) {
        let scoped = incoming.filter { $0.sessionId == sessionId }
        var incomingById = Dictionary<String, Approval>()
        for approval in scoped {
            incomingById[approval.approvalId] = approval
        }

        var merged = state.approvals.filter { $0.sessionId == sessionId }
        for index in merged.indices {
            let local = merged[index]
            if let server = incomingById[local.approvalId],
               shouldAccept(server, over: local) {
                merged[index] = server
            }
        }
        let knownIds = Set(merged.map(\.approvalId))
        for approval in scoped where !knownIds.contains(approval.approvalId) {
            merged.append(approval)
        }
        // Trust only survives for requests the Host still reports pending.
        let pendingIds = Set(
            merged.filter { $0.state == .pending }.map(\.approvalId)
        )
        trustedPendingApprovalIds.formIntersection(pendingIds)
        // A pending approval the Host no longer lists was resolved or expired
        // elsewhere. Keep the card with a terminal state so it cannot be
        // clicked and the user still sees what happened.
        for index in merged.indices where merged[index].state == .pending {
            if incomingById[merged[index].approvalId] == nil {
                merged[index].state = missingPendingState
            }
        }
        state.approvals = merged
    }

    /// A decided local card must never be downgraded back to pending by an
    /// older pending-only refresh. A server terminal state with a newer
    /// version still wins; a locally unavailable or expired card may recover
    /// when the Host reports it pending again.
    func shouldAccept(_ server: Approval, over local: Approval) -> Bool {
        guard local.state.isTerminal else { return true }
        if server.state == .pending {
            switch local.state {
            case .unavailable, .expired:
                return true
            case .changed:
                return server.version > local.version
            default:
                return false
            }
        }
        return server.version >= local.version
    }

    /// The Host's approval listing is the authority for validity. A pending
    /// request it still returns is valid even if the local clock disagrees.
    func trustPendingApprovalsReportedByServer(_ loaded: [Approval]) {
        let nowMs = approvalClock.timeIntervalSince1970 * 1000
        for approval in loaded
        where approval.sessionId == sessionId
            && approval.state == .pending
            && nowMs >= Double(approval.expiresAtUnixMs) {
            trustedPendingApprovalIds.insert(approval.approvalId)
        }
    }

    func markPendingApprovalsUnavailable() {
        for index in state.approvals.indices where state.approvals[index].state == .pending {
            state.approvals[index].state = .unavailable
        }
    }

    func markApprovalUnavailable(_ approvalID: String) {
        guard let index = state.approvals.firstIndex(where: { $0.approvalId == approvalID }),
              state.approvals[index].state == .pending else { return }
        state.approvals[index].state = .unavailable
    }

    func reportFatalIfNeeded(_ code: AppErrorCode) {
        guard code == .revoked || code == .notPaired else { return }
        onFatalError?(code)
    }
}
