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
    @State private var olderHistoryAnchorId: String?

    var body: some View {
        ScrollViewReader { proxy in
            List {
                ConversationRowsView(
                    bridge: bridge,
                    reasoningVisible: reasoningVisible,
                    hostId: hostId,
                    sessionId: sessionId
                )
                Color.clear
                    .frame(height: 1)
                    .id(bottomAnchorId)
                    .listRowSeparator(.hidden)
                    .listRowBackground(Color.clear)
                    .listRowInsets(EdgeInsets())
            }
            .listStyle(.plain)
            .scrollContentBackground(.hidden)
            .environment(\.defaultMinListRowHeight, 1)
            .defaultScrollAnchor(.bottom)
            .scrollDismissesKeyboard(.interactively)
            .onScrollGeometryChange(for: Bool.self) { geometry in
                geometry.contentOffset.y + geometry.containerSize.height
                    >= geometry.contentSize.height - 120
            } action: { _, nearBottom in
                isNearBottom = nearBottom
            }
            .onChange(of: conversation?.timeline.last?.id) { _, _ in
                guard isNearBottom else { return }
                proxy.scrollTo(bottomAnchorId, anchor: .bottom)
            }
            .onChange(of: bridge.scrollToBottomNonce) { _, _ in
                isNearBottom = true
                proxy.scrollTo(bottomAnchorId, anchor: .bottom)
            }
            .onChange(of: conversation?.history.loading ?? false) { _, loading in
                if loading {
                    olderHistoryAnchorId = conversation?.timeline.first?.id
                } else if let anchorId = olderHistoryAnchorId {
                    olderHistoryAnchorId = nil
                    if conversation?.timeline.first?.id != anchorId {
                        proxy.scrollTo(anchorId, anchor: .top)
                    }
                }
            }
            .onChange(of: liveScrollTrigger) { _, _ in
                guard isNearBottom, !bridge.live.isEmpty else { return }
                proxy.scrollTo(bottomAnchorId, anchor: .bottom)
            }
            .onChange(of: bridge.isConversationRunning) { _, running in
                guard running, isNearBottom else { return }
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
