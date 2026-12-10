// Lazy transcript rows: history header, committed timeline items, live preview,
// approvals, and question batches from AppStateBridge.

import SwiftUI
import WhaleReinMobile

struct ConversationRowsView: View {
    let bridge: AppStateBridge
    let reasoningVisible: Bool
    let hostId: String
    let sessionId: String

    private var conversation: ConversationSnapshot? { bridge.conversation }

    var body: some View {
        LazyVStack(alignment: .leading, spacing: 12) {
            ConversationHistoryHeaderView(bridge: bridge)

            if let conversation {
                ForEach(conversation.timeline) { item in
                    MessageRowView(
                        bridge: bridge,
                        item: item,
                        reasoningVisible: reasoningVisible,
                        hostId: hostId,
                        sessionId: sessionId
                    )
                }

                if reasoningVisible, !bridge.live.reasoning.isEmpty {
                    LiveReasoningPreviewRow(text: bridge.live.reasoning)
                }

                if !bridge.live.text.isEmpty {
                    LivePreviewRow(text: bridge.live.text)
                }

                ForEach(conversation.approvals) { approval in
                    ApprovalCardView(bridge: bridge, approval: approval)
                }

                QuestionStatusView(bridge: bridge)
                ForEach(conversation.questions.batches) { batch in
                    QuestionCardView(bridge: bridge, batch: batch)
                }
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
    }
}
