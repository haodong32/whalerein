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
                ForEach(conversation.timeline.filter { !bridge.discardedItemIds.contains($0.itemId) }) { item in
                    MessageRowView(
                        bridge: bridge,
                        item: item,
                        reasoningVisible: reasoningVisible,
                        hostId: hostId,
                        sessionId: sessionId
                    )
                }

                if !bridge.live.isEmpty {
                    WorkingPreviewView(bridge: bridge)
                }
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
    }
}
