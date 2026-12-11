// One pinned approval-or-question slot directly above the composer.

import SwiftUI
import WhaleReinMobile

struct PendingInputSlotView: View {
    let bridge: AppStateBridge
    @State private var index = 0

    private enum Item: Identifiable {
        case approval(ApprovalItem)
        case question(AppQuestionBatchView)

        var id: String {
            switch self {
            case .approval(let value): "approval/\(value.approvalId)"
            case .question(let value): "question/\(value.batchId)"
            }
        }
    }

    private var items: [Item] {
        let approvals = (bridge.conversation?.approvals ?? []).map(Item.approval)
        let questions = (bridge.conversation?.questions.batches ?? [])
            .filter { $0.answerable && !$0.contentUnavailable }
            .map(Item.question)
        return approvals + questions
    }

    var body: some View {
        if !items.isEmpty {
            VStack(spacing: 6) {
                if items.count > 1 {
                    HStack(spacing: 8) {
                        Button {
                            index = (index - 1 + items.count) % items.count
                        } label: {
                            Image(systemName: "chevron.left")
                        }
                        Text(verbatim: "\(min(index, items.count - 1) + 1) / \(items.count)")
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                        Button {
                            index = (index + 1) % items.count
                        } label: {
                            Image(systemName: "chevron.right")
                        }
                    }
                    .buttonStyle(.borderless)
                }
                slot(items[min(index, items.count - 1)])
            }
            .onChange(of: items.count) { _, count in
                if index >= count { index = max(0, count - 1) }
            }
            .accessibilityIdentifier("composer.pendingSlot")
        }
    }

    @ViewBuilder
    private func slot(_ item: Item) -> some View {
        switch item {
        case .approval(let approval):
            ApprovalCardView(bridge: bridge, approval: approval)
        case .question(let batch):
            QuestionCardView(bridge: bridge, batch: batch)
        }
    }
}