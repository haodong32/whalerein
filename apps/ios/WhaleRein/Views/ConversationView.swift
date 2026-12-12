// Minimal conversation screen. Normal state shows one title line only; a short
// subtitle appears only while connecting or when the Host/Agent is unavailable.

import SwiftUI
import WhaleReinMobile

struct ConversationView: View {
    let bridge: AppStateBridge
    let hostId: String
    let sessionId: String
    let sessionTitle: String
    let reasoningVisible: Bool
    let defaultRunningDelivery: AppDeliveryChoice
    let isCached: Bool
    let isCurrent: () -> Bool
    var onShowDetails: () -> Void = {}
    var onFork: () -> Void = {}

    @FocusState private var composerFocused: Bool
    private var conversation: ConversationSnapshot? {
        guard let current = bridge.conversation,
              current.session?.hostId == hostId,
              current.session?.sessionId == sessionId
        else { return nil }
        return current
    }

    var body: some View {
        VStack(spacing: 0) {
            content
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            ComposerView(
                bridge: bridge,
                hostId: hostId,
                sessionId: sessionId,
                isCached: isCached,
                defaultRunningDelivery: defaultRunningDelivery,
                focused: $composerFocused
            )
        }
        .background(Color(.systemBackground))
        .navigationTitle(sessionTitle)
        .inlineNavigationTitle()
        .navigationSubtitleIfPresent(subtitle)
        .toolbarTitleMenu {
            Button(L10n.sessionsDetailsTitle.key, action: onShowDetails)
            Button(L10n.sessionsForkAction.key, action: onFork)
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

    private var subtitle: String? {
        guard let conversation else { return L10n.conversationConnecting.string }
        switch conversation.availability {
        case .live:
            return nil
        case .connecting:
            return L10n.conversationConnecting.string
        case .hostOffline:
            return L10n.conversationOfflineHost.string
        case .agentOffline:
            if let name = conversation.agentName, !name.isEmpty {
                return "\(name) \(L10n.sessionsAgentOffline.string)"
            }
            return L10n.conversationOfflineAgent.string
        case .unavailable:
            return conversation.error.map {
                L10nKey.errorKey(for: AppStateBridge.appErrorCode($0.code)).string
            } ?? L10n.errorUnavailable.string
        }
    }

    @ViewBuilder
    private var content: some View {
        if conversation == nil || (conversation?.status == .loading && isEmpty) {
            ProgressView()
                .controlSize(.regular)
                .accessibilityLabel(L10n.conversationConnecting.key)
                .accessibilityIdentifier("conversation.loading")
        } else if conversation?.status == .failed && isEmpty {
            unavailable
        } else if isEmpty {
            emptyConversation
        } else {
            transcript
        }
    }

    private var isEmpty: Bool {
        guard let conversation else { return true }
        return conversation.timeline.isEmpty
            && conversation.approvals.isEmpty
            && conversation.questions.batches.isEmpty
            && bridge.live.isEmpty
    }

    private var unavailable: some View {
        let code = conversation?.error.map { AppStateBridge.appErrorCode($0.code) } ?? .internalError
        return ContentUnavailableView {
            Label(L10n.commonError.key, systemImage: "wifi.slash")
        } description: {
            Text(L10nKey.errorKey(for: code).key)
        } actions: {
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
        .accessibilityIdentifier("conversation.error")
    }

    private var emptyConversation: some View {
        VStack(spacing: 12) {
            Image(systemName: "folder")
                .font(.system(size: 30))
                .foregroundStyle(.tertiary)
            Text(verbatim: emptyContext)
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .padding(.horizontal, 24)
            Text(L10n.conversationEmptyPrompt.key)
                .font(.headline)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .contentShape(Rectangle())
        .onTapGesture { composerFocused = true }
        .accessibilityIdentifier("conversation.empty")
    }

    private var emptyContext: String {
        let row = bridge.sessionRows.first {
            $0.hostId == hostId && $0.sessionId == sessionId
        }
        let folder = row.map { $0.cwd.isEmpty ? "~" : URL(fileURLWithPath: $0.cwd).lastPathComponent } ?? "~"
        if let agent = bridge.agentName(forRow: row), !agent.isEmpty {
            return "\(folder) · \(agent)"
        }
        return folder
    }

    private var transcript: some View {
        VStack(spacing: 0) {
            if conversation?.history.cached == true && conversation?.availability != .live && !isEmpty {
                Text(L10n.conversationCachedOnly.key)
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(.secondary)
                    .padding(.horizontal, 10)
                    .padding(.vertical, 4)
                    .background(.ultraThinMaterial, in: Capsule())
                    .padding(.top, 8)
                    .accessibilityIdentifier("conversation.cachedBanner")
            }
            ConversationTranscriptView(
                bridge: bridge,
                reasoningVisible: reasoningVisible,
                hostId: hostId,
                sessionId: sessionId
            )
        }
    }
}