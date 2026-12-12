// Scrollable conversation transcript backed by a native UIKit UICollectionView
// with a floating Jump-to-Bottom control.

import SwiftUI
import WhaleReinMobile

struct ConversationTranscriptView: View {
    let bridge: AppStateBridge
    let reasoningVisible: Bool
    let hostId: String
    let sessionId: String

    @State private var isNearBottom = true
    @State private var hasUnreadBelow = false
    @State private var jumpNonce = 0

    var body: some View {
        TranscriptCollectionView(
            bridge: bridge,
            reasoningVisible: reasoningVisible,
            hostId: hostId,
            sessionId: sessionId,
            scrollToBottomTrigger: bridge.scrollToBottomNonce + jumpNonce,
            isNearBottom: $isNearBottom,
            hasUnreadBelow: $hasUnreadBelow
        )
        .overlay(alignment: .bottomTrailing) {
            if !isNearBottom {
                Button {
                    jumpNonce &+= 1
                    isNearBottom = true
                    hasUnreadBelow = false
                } label: {
                    Image(systemName: "arrow.down")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(.primary)
                        .frame(width: 40, height: 40)
                        .liquidGlass(in: Circle())
                        .overlay(alignment: .topTrailing) {
                            if hasUnreadBelow {
                                Circle()
                                    .fill(Color.accentColor)
                                    .frame(width: 9, height: 9)
                                    .offset(x: -1, y: 1)
                            }
                        }
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .padding(.trailing, 16)
                .padding(.bottom, 12)
                .transition(.scale.combined(with: .opacity))
                .accessibilityLabel(Text(L10n.conversationScrollToBottom.key))
                .accessibilityIdentifier("conversation.jumpToBottom")
            }
        }
        .animation(.snappy(duration: 0.2), value: isNearBottom)
    }
}
