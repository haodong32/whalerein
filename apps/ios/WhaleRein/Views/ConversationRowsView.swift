// Transcript list rows: history header, committed timeline items, and live
// working preview rendered inside a native UICollectionView-backed List.

import SwiftUI
import WhaleReinMobile

struct ConversationRowsView: View {
    let bridge: AppStateBridge
    let reasoningVisible: Bool
    let hostId: String
    let sessionId: String

    private var conversation: ConversationSnapshot? { bridge.conversation }

    var body: some View {
        ConversationHistoryHeaderView(bridge: bridge)
            .transcriptListRow()

        if let conversation {
            ForEach(conversation.timeline) { item in
                MessageRowView(
                    bridge: bridge,
                    item: item,
                    reasoningVisible: reasoningVisible,
                    hostId: hostId,
                    sessionId: sessionId
                )
                .transcriptListRow()
            }

            if !bridge.live.isEmpty || (bridge.isConversationRunning && !bridge.isSending) {
                WorkingPreviewView(bridge: bridge)
                    .transcriptListRow()
            }
        }
    }
}

private extension View {
    func transcriptListRow() -> some View {
        self
            .listRowSeparator(.hidden)
            .listRowBackground(Color.clear)
            .listRowInsets(EdgeInsets(top: 8, leading: 16, bottom: 8, trailing: 16))
    }
}
