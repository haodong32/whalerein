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

    private var usesLazyStack: Bool {
        (conversation?.timeline.count ?? 0) > 80
    }

    var body: some View {
        Group {
            if usesLazyStack {
                LazyVStack(alignment: .leading, spacing: 16) {
                    rows
                }
            } else {
                VStack(alignment: .leading, spacing: 16) {
                    rows
                }
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 12)
    }

    @ViewBuilder
    private var rows: some View {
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

            if !bridge.live.isEmpty || (bridge.isConversationRunning && !bridge.isSending) {
                WorkingPreviewView(bridge: bridge)
            }
        }
    }
}
