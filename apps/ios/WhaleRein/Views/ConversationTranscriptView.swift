// Scrollable conversation transcript backed by a native UIKit UICollectionView.
// The floating Jump-to-Bottom control is anchored by ConversationView above the
// composer safe-area inset, so this view only forwards the scroll state.

import SwiftUI
import WhaleReinMobile

struct ConversationTranscriptView: View {
    let bridge: AppStateBridge
    let reasoningVisible: Bool
    let hostId: String
    let sessionId: String
    let scrollToBottomTrigger: Int
    @Binding var isNearBottom: Bool
    @Binding var hasUnreadBelow: Bool

    var body: some View {
        TranscriptCollectionView(
            bridge: bridge,
            reasoningVisible: reasoningVisible,
            hostId: hostId,
            sessionId: sessionId,
            scrollToBottomTrigger: scrollToBottomTrigger,
            isNearBottom: $isNearBottom,
            hasUnreadBelow: $hasUnreadBelow
        )
        .ignoresSafeArea(.container, edges: [.top, .bottom])
    }
}
