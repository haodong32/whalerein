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
    var bottomContentInset: CGFloat = 0
    @Binding var isNearBottom: Bool
    @Binding var hasUnreadBelow: Bool
    var onInitialLayoutReady: (() -> Void)? = nil

    var body: some View {
        TranscriptCollectionView(
            bridge: bridge,
            reasoningVisible: reasoningVisible,
            hostId: hostId,
            sessionId: sessionId,
            scrollToBottomTrigger: scrollToBottomTrigger,
            bottomContentInset: bottomContentInset,
            isNearBottom: $isNearBottom,
            hasUnreadBelow: $hasUnreadBelow,
            onInitialLayoutReady: onInitialLayoutReady
        )
        // Edge-to-edge frame enables iOS 26 soft scroll-edge effects behind
        // the navigation bar and floating composer; because ignoring the
        // container bottom safe area strips SwiftUI's `safeAreaInset` from
        // UIKit, the measured composer height is forwarded explicitly via
        // `bottomContentInset`.
        .ignoresSafeArea(.container, edges: [.top, .bottom])
    }
}
