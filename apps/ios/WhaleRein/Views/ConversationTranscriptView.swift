// Scrollable conversation transcript with automatic scroll-to-latest behavior.

import SwiftUI
import WhaleReinMobile

struct ConversationTranscriptView: View {
    let bridge: AppStateBridge
    let reasoningVisible: Bool
    let hostId: String
    let sessionId: String

    private var conversation: ConversationSnapshot? { bridge.conversation }
    private var bottomAnchorId: String { "conversation.bottom" }

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView {
                ConversationRowsView(
                    bridge: bridge,
                    reasoningVisible: reasoningVisible,
                    hostId: hostId,
                    sessionId: sessionId
                )
                Color.clear
                    .frame(height: 1)
                    .id(bottomAnchorId)
            }
            .scrollDismissesKeyboard(.interactively)
            .onChange(of: conversation?.timeline.count ?? 0) { _, _ in
                withAnimation(.easeOut(duration: 0.2)) {
                    proxy.scrollTo(bottomAnchorId, anchor: .bottom)
                }
            }
        }
    }
}
