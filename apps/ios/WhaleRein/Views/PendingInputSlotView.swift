// One pinned approval-or-question slot directly above the composer.

import SwiftUI
import WhaleReinMobile

struct PendingSlotPager {
    let current: Int
    let total: Int
    let previous: () -> Void
    let next: () -> Void
}

struct PendingSlotPagerControls: View {
    let pager: PendingSlotPager

    var body: some View {
        HStack(spacing: 2) {
            Button(action: pager.previous) {
                Image(systemName: "chevron.left")
                    .font(.caption.weight(.semibold))
                    .frame(width: 32, height: 32)
                    .contentShape(Rectangle())
            }
            Text(verbatim: "\(pager.current)/\(pager.total)")
                .font(.caption.monospacedDigit().weight(.medium))
                .foregroundStyle(.secondary)
                .padding(.horizontal, 2)
            Button(action: pager.next) {
                Image(systemName: "chevron.right")
                    .font(.caption.weight(.semibold))
                    .frame(width: 32, height: 32)
                    .contentShape(Rectangle())
            }
        }
        .buttonStyle(.plain)
        .foregroundStyle(.secondary)
        .padding(.horizontal, 2)
        .background(Color(.tertiarySystemFill), in: Capsule())
    }
}

struct PendingInputSlotView: View {
    let bridge: AppStateBridge
    @State private var index = 0
    @State private var autoPresentItemID: String?

    /// The row identity includes the guard token so SwiftUI recreates the
    /// question card (and its draft state) when the batch guard changes.
    static func questionItemID(batch: AppQuestionBatchView) -> String {
        "question/\(batch.batchId)/\(batch.guardToken)"
    }

    enum Item: Identifiable {
        case approval(ApprovalItem)
        case question(AppQuestionBatchView)

        var id: String {
            switch self {
            case .approval(let value): "approval/\(value.approvalId)"
            case .question(let value): PendingInputSlotView.questionItemID(batch: value)
            }
        }
    }

    static func matchingIndex(
        for target: PendingSessionFocus.Target,
        in items: [Item]
    ) -> Int? {
        switch target {
        case let .approval(requestedID):
            return items.firstIndex { item in
                guard case let .approval(approval) = item else { return false }
                return requestedID == nil || approval.approvalId == requestedID
            }
        case let .question(requestedID):
            return items.firstIndex { item in
                guard case let .question(batch) = item else { return false }
                guard !batch.contentUnavailable else { return false }
                return requestedID == nil || batch.batchId == requestedID
            }
        case .anyPending:
            // The "next review" capsule only knows the session needs the user,
            // not which kind is pending. Approvals win over questions; each
            // branch is checked explicitly instead of defaulting to index 0 so a
            // question-only conversation still opens its first answerable batch.
            if let approvalIndex = items.firstIndex(where: { item in
                if case .approval = item { return true }
                return false
            }) {
                return approvalIndex
            }
            return items.firstIndex { item in
                guard case let .question(batch) = item else { return false }
                return !batch.contentUnavailable
            }
        }
    }

    private var items: [Item] {
        let approvals = (bridge.conversation?.approvals ?? [])
            .filter(\.actionable)
            .map(Item.approval)
        let questions = (bridge.conversation?.questions.batches ?? [])
            .filter(\.answerable)
            .map(Item.question)
        return approvals + questions
    }

    private var sessionKey: String {
        "\(bridge.openHostId)/\(bridge.openSessionId)"
    }

    var body: some View {
        if !items.isEmpty {
            let safeIndex = min(index, items.count - 1)
            let activeItem = items[safeIndex]
            let pager: PendingSlotPager? = items.count > 1
                ? PendingSlotPager(
                    current: safeIndex + 1,
                    total: items.count,
                    previous: { index = (safeIndex - 1 + items.count) % items.count },
                    next: { index = (safeIndex + 1) % items.count }
                )
                : nil
            slot(activeItem, pager: pager)
                .id("\(sessionKey)/\(activeItem.id)")
                .onAppear {
                    reconcilePendingFocus()
                }
                .onChange(of: bridge.pendingSessionFocus) { _, _ in
                    reconcilePendingFocus()
                }
                .onChange(of: items.map(\.id)) { _, _ in
                    if index >= items.count { index = max(0, items.count - 1) }
                    reconcilePendingFocus()
                }
                .onChange(of: bridge.conversation?.revision) { _, _ in
                    reconcilePendingFocus()
                }
                .onChange(of: sessionKey) { _, _ in
                    index = 0
                    autoPresentItemID = nil
                    reconcilePendingFocus()
                }
                .sensoryFeedback(.impact(weight: .light), trigger: items.first?.id)
                .accessibilityIdentifier("composer.pendingSlot")
        }
    }

    private func reconcilePendingFocus() {
        guard let focus = bridge.pendingSessionFocus,
              focus.hostId == bridge.openHostId,
              focus.sessionId == bridge.openSessionId
        else { return }
        if let matchedIndex = Self.matchingIndex(for: focus.target, in: items) {
            index = matchedIndex
            autoPresentItemID = items[matchedIndex].id
            bridge.clearPendingSessionFocus()
        } else {
            bridge.clearStalePendingFocusIfSettled(
                hostId: bridge.openHostId,
                sessionId: bridge.openSessionId
            )
        }
    }

    @ViewBuilder
    private func slot(_ item: Item, pager: PendingSlotPager?) -> some View {
        let shouldAutoPresent = autoPresentItemID == item.id
        switch item {
        case .approval(let approval):
            ApprovalCardView(
                bridge: bridge,
                approval: approval,
                pager: pager,
                autoPresent: shouldAutoPresent,
                onAutoPresentConsumed: { autoPresentItemID = nil }
            )
        case .question(let batch):
            QuestionCardView(
                bridge: bridge,
                batch: batch,
                pager: pager,
                autoPresent: shouldAutoPresent,
                onAutoPresentConsumed: { autoPresentItemID = nil }
            )
        }
    }
}
