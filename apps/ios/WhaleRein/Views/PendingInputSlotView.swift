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

    /// The row identity includes the guard token so SwiftUI recreates the
    /// question card (and its draft state) when the batch guard changes.
    static func questionItemID(batch: AppQuestionBatchView) -> String {
        "question/\(batch.batchId)/\(batch.guardToken)"
    }

    private enum Item: Identifiable {
        case approval(ApprovalItem)
        case question(AppQuestionBatchView)

        var id: String {
            switch self {
            case .approval(let value): "approval/\(value.approvalId)"
            case .question(let value): PendingInputSlotView.questionItemID(batch: value)
            }
        }
    }

    private var items: [Item] {
        let approvals = (bridge.conversation?.approvals ?? [])
            .filter(\.actionable)
            .map(Item.approval)
        let questions = (bridge.conversation?.questions.batches ?? [])
            .filter { $0.answerable && !$0.contentUnavailable }
            .map(Item.question)
        return approvals + questions
    }

    var body: some View {
        if !items.isEmpty {
            let safeIndex = min(index, items.count - 1)
            let pager: PendingSlotPager? = items.count > 1
                ? PendingSlotPager(
                    current: safeIndex + 1,
                    total: items.count,
                    previous: { index = (safeIndex - 1 + items.count) % items.count },
                    next: { index = (safeIndex + 1) % items.count }
                )
                : nil
            slot(items[safeIndex], pager: pager)
                .id("\(bridge.openHostId)/\(bridge.openSessionId)/\(items[safeIndex].id)")
                .onChange(of: items.count) { _, count in
                    if index >= count { index = max(0, count - 1) }
                }
                .onChange(of: "\(bridge.openHostId)/\(bridge.openSessionId)") { _, _ in
                    index = 0
                }
                .sensoryFeedback(.impact(weight: .light), trigger: items.first?.id)
                .accessibilityIdentifier("composer.pendingSlot")
        }
    }

    @ViewBuilder
    private func slot(_ item: Item, pager: PendingSlotPager?) -> some View {
        switch item {
        case .approval(let approval):
            ApprovalCardView(bridge: bridge, approval: approval, pager: pager)
        case .question(let batch):
            QuestionCardView(bridge: bridge, batch: batch, pager: pager)
        }
    }
}
