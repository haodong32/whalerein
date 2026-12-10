// Conversation screen backed directly by AppStateBridge.

import SwiftUI
import WhaleReinMobile

struct ConversationView: View {
    let bridge: AppStateBridge
    let hostId: String
    let sessionId: String
    let sessionTitle: String
    let reasoningVisible: Bool
    let isCached: Bool
    let isCurrent: () -> Bool
    @FocusState private var composerFocused: Bool

    private var conversation: ConversationSnapshot? { bridge.conversation }

    var body: some View {
        conversationWithComposer
            .background(Color(.systemBackground))
            .navigationTitle(sessionTitle)
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .principal) {
                    VStack(spacing: 1) {
                        Text(sessionTitle)
                            .font(.headline)
                            .lineLimit(1)
                        HostConnectionStatusChrome(
                            status: bridge.hostStatus(for: hostId)
                        )
                    }
                }
            }
            .task(id: "\(hostId)/\(sessionId)") {
                await bridge.openConversation(
                    hostId: hostId,
                    sessionId: sessionId,
                    title: sessionTitle
                )
            }
            .onDisappear {
                if isCurrent() {
                    bridge.closeConversation()
                }
            }
    }

    @ViewBuilder
    private var conversationWithComposer: some View {
        VStack(spacing: 0) {
            content
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            ComposerView(
                bridge: bridge,
                hostId: hostId,
                sessionId: sessionId,
                isCached: isCached,
                focused: $composerFocused
            )
        }
    }

    @ViewBuilder
    private var content: some View {
        switch conversation?.status ?? .idle {
        case .idle, .loading:
            if conversation?.timeline.isEmpty ?? true {
                VStack(spacing: 12) {
                    ProgressView()
                    Text(L10n.commonLoading.key)
                        .foregroundStyle(.secondary)
                }
                .accessibilityIdentifier("conversation.loading")
            } else {
                ConversationTranscriptView(
                    bridge: bridge,
                    reasoningVisible: reasoningVisible,
                    hostId: hostId,
                    sessionId: sessionId
                )
            }
        case .failed:
            if conversation?.timeline.isEmpty ?? true {
                let code = conversation?.error.map { AppStateBridge.appErrorCode($0.code) } ?? .internalError
                VStack(spacing: 12) {
                    Text(L10n.errorInternal.key)
                        .font(.headline)
                    Text(L10nKey.errorKey(for: code).key)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .multilineTextAlignment(.center)
                    Button(L10n.commonRetry.key) {
                        Task {
                            await bridge.openConversation(
                                hostId: hostId,
                                sessionId: sessionId,
                                title: sessionTitle
                            )
                        }
                    }
                    .accessibilityIdentifier("conversation.retry")
                }
                .padding()
                .accessibilityIdentifier("conversation.error")
            } else {
                ConversationTranscriptView(
                    bridge: bridge,
                    reasoningVisible: reasoningVisible,
                    hostId: hostId,
                    sessionId: sessionId
                )
            }
        case .ready:
            if conversation?.timeline.isEmpty ?? true,
               conversation?.approvals.isEmpty ?? true,
               conversation?.questions.batches.isEmpty ?? true,
               bridge.live.isEmpty {
                Text(L10n.conversationEmpty.key)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("conversation.empty")
            } else {
                ConversationTranscriptView(
                    bridge: bridge,
                    reasoningVisible: reasoningVisible,
                    hostId: hostId,
                    sessionId: sessionId
                )
            }
        }
    }
}
