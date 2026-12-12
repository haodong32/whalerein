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
    private var liveScrollTrigger: Int {
        bridge.live.text.count + bridge.live.reasoning.count + bridge.live.tools.count
    }
    @State private var isNearBottom = true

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
            .defaultScrollAnchor(.bottom)
            .scrollDismissesKeyboard(.interactively)
            .onScrollGeometryChange(for: Bool.self) { geometry in
                geometry.contentOffset.y + geometry.containerSize.height
                    >= geometry.contentSize.height - 120
            } action: { _, nearBottom in
                isNearBottom = nearBottom
            }
            .onChange(of: conversation?.timeline.count ?? 0) { _, _ in
                guard isNearBottom else { return }
                withAnimation(.easeOut(duration: 0.2)) {
                    proxy.scrollTo(bottomAnchorId, anchor: .bottom)
                }
            }
            .onChange(of: liveScrollTrigger) { _, _ in
                guard isNearBottom, !bridge.live.isEmpty else { return }
                proxy.scrollTo(bottomAnchorId, anchor: .bottom)
            }
            .overlay(alignment: .bottomTrailing) {
                if !isNearBottom {
                    Button {
                        withAnimation(.snappy) {
                            proxy.scrollTo(bottomAnchorId, anchor: .bottom)
                        }
                        isNearBottom = true
                    } label: {
                        Image(systemName: "arrow.down")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(.primary)
                            .frame(width: 40, height: 40)
                            .liquidGlass(in: Circle())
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
        }
    }
}
