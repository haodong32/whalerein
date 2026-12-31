// Scrollable conversation transcript backed by a native UIKit UICollectionView.
// The floating Jump-to-Bottom control is anchored by ConversationView above the
// composer safe-area inset, so this view only forwards the scroll state.

import SwiftUI
import WhaleReinMobile

struct ConversationTranscriptView: View {
    let bridge: AppStateBridge
    let reasoningVisible: Bool
    var wrapCodeLines: Bool = false
    let hostId: String
    let sessionId: String
    let scrollToBottomTrigger: Int
    var bottomContentInset: CGFloat = 0
    @Binding var isNearBottom: Bool
    @Binding var hasUnreadBelow: Bool
    var onInitialLayoutReady: (() -> Void)? = nil
    var onReuseInComposer: ((String) -> Void)? = nil
    var onDismissKeyboard: (() -> Void)? = nil

    var body: some View {
        TranscriptCollectionView(
            bridge: bridge,
            reasoningVisible: reasoningVisible,
            wrapCodeLines: wrapCodeLines,
            hostId: hostId,
            sessionId: sessionId,
            scrollToBottomTrigger: scrollToBottomTrigger,
            bottomContentInset: bottomContentInset,
            isNearBottom: $isNearBottom,
            hasUnreadBelow: $hasUnreadBelow,
            onInitialLayoutReady: onInitialLayoutReady,
            onReuseInComposer: onReuseInComposer,
            onDismissKeyboard: onDismissKeyboard
        )
        // Edge-to-edge frame enables iOS 26 soft scroll-edge effects behind
        // the navigation bar and floating composer. Ignoring both `.container`
        // and `.keyboard` keeps the collection view's bounds and bottom safe
        // area constant during keyboard transitions so UIKit owns the bottom
        // inset as a single source of truth (no two-phase resize fight or
        // 34pt home-indicator double-counting).
        .ignoresSafeArea([.container, .keyboard], edges: [.top, .bottom])
    }
}
