// Edge-to-edge conversation screen. The transcript owns the whole canvas and
// the composer floats in a bottom safe-area inset. The navigation subtitle is a
// passive readout: it never duplicates the composer's recovery affordance.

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
    var onToggleReasoning: (() -> Void)? = nil
    var onShowDetails: () -> Void = {}
    var onFork: () -> Void = {}

    @FocusState private var composerFocused: Bool
    @State private var transcriptNearBottom = true
    @State private var hasUnreadBelow = false
    @State private var transcriptReady = false
    @State private var jumpNonce = 0
    @State private var composerHeight: CGFloat = 0

    private var conversation: ConversationSnapshot? {
        guard let current = bridge.conversation,
              current.session?.hostId == hostId,
              current.session?.sessionId == sessionId
        else { return nil }
        return current
    }

    private var row: SessionRow? {
        bridge.sessionRows.first { $0.hostId == hostId && $0.sessionId == sessionId }
    }

    var resolvedTitle: String {
        bridge.conversationTitle(hostId: hostId, sessionId: sessionId) ?? sessionTitle
    }

    var body: some View {
        content
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(Color(.systemBackground))
            .modifier(ConversationScrollEdgeModifier())
            .overlay(alignment: .bottomTrailing) {
                // Above the scroll-edge feather so the floating control is
                // never washed out by the pre-iOS 26 gradient.
                jumpToBottomControl
                    .padding(.trailing, 16)
                    .padding(.bottom, 8)
                    .animation(.snappy(duration: 0.2), value: transcriptNearBottom)
            }
            .safeAreaInset(edge: .bottom, spacing: 0) {
                if showsComposer {
                    ComposerView(
                        bridge: bridge,
                        hostId: hostId,
                        sessionId: sessionId,
                        isCached: isCached,
                        defaultRunningDelivery: defaultRunningDelivery,
                        focused: $composerFocused
                    )
                    .modifier(ComposerBackdropModifier())
                    .onGeometryChange(for: CGFloat.self) { proxy in
                        proxy.size.height
                    } action: { height in
                        composerHeight = height
                    }
                }
            }
            .onAppear { bridge.defaultRunningDelivery = defaultRunningDelivery }
            .onChange(of: defaultRunningDelivery) { _, value in
                bridge.defaultRunningDelivery = value
            }
            .task { StreamMarkdownEngine.warmUp() }
            .navigationTitle(resolvedTitle)
            .inlineNavigationTitle()
            .navigationSubtitleIfPresent(subtitle)
            .toolbarTitleMenu {
                Button(L10n.sessionsDetailsTitle.key, action: onShowDetails)
                if canFork {
                    Button(L10n.sessionsForkAction.key, action: onFork)
                }
                if let onToggleReasoning {
                    Divider()
                    Button(action: onToggleReasoning) {
                        if reasoningVisible {
                            Label(L10n.settingsReasoning.key, systemImage: "checkmark")
                        } else {
                            Text(L10n.settingsReasoning.key)
                        }
                    }
                }
            }
    }

    private var canFork: Bool {
        if let conversation {
            return conversation.composer.canFork
        }
        return row?.canFork == true
    }

    // MARK: - Passive connection readout

    private var subtitle: String? {
        guard let conversation else {
            return bridge.hostStatus(for: hostId, fallbackOnline: false).isOnline
                ? nil
                : L10nKey.conversationConnecting.string
        }
        switch conversation.availability {
        case .live:
            // A single-Agent Host keeps one quiet title line; a multi-Agent Host
            // names the Agent that owns this conversation.
            guard bridge.sessionList?.isMultiAgent == true else { return nil }
            return resolvedAgentName(conversation)
        case .reconnecting:
            return L10nKey.conversationConnectionReconnecting.string
        case .hostOffline:
            return L10nKey.conversationOfflineHost.string
        case .agentOffline:
            if let name = resolvedAgentName(conversation) {
                return "\(name) \(L10nKey.sessionsAgentOffline.string)"
            }
            return L10nKey.conversationOfflineAgent.string
        case .sessionDeleted:
            return L10nKey.conversationConnectionTerminal.string
        case .unavailable:
            guard let error = conversation.error else {
                return L10nKey.conversationConnectionTerminal.string
            }
            return L10nKey.errorKey(for: AppStateBridge.appErrorCode(error.code)).string
        }
    }

    private func resolvedAgentName(_ conversation: ConversationSnapshot) -> String? {
        for candidate in [conversation.agentName, row?.agentName] {
            if let candidate, !candidate.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                return candidate
            }
        }
        return nil
    }

    // MARK: - Canvas

    @ViewBuilder
    private var loadingIndicator: some View {
        ProgressView()
            .controlSize(.regular)
            .accessibilityLabel(L10n.conversationConnecting.key)
            .accessibilityIdentifier("conversation.loading")
    }

    @ViewBuilder
    private var content: some View {
        if conversation == nil || (conversation?.status == .loading && isEmpty) {
            loadingIndicator
        } else if conversation?.status == .failed && isEmpty {
            unavailable
        } else if isEmpty {
            emptyConversation
        } else {
            ZStack {
                ConversationTranscriptView(
                    bridge: bridge,
                    reasoningVisible: reasoningVisible,
                    hostId: hostId,
                    sessionId: sessionId,
                    scrollToBottomTrigger: bridge.scrollToBottomNonce + jumpNonce,
                    bottomContentInset: showsComposer ? composerHeight : 0,
                    isNearBottom: $transcriptNearBottom,
                    hasUnreadBelow: $hasUnreadBelow,
                    onInitialLayoutReady: {
                        guard !transcriptReady else { return }
                        var transaction = Transaction()
                        transaction.animation = nil
                        withTransaction(transaction) {
                            transcriptReady = true
                        }
                    }
                )
                if !transcriptReady {
                    loadingIndicator
                }
            }
            .onChange(of: "\(hostId)/\(sessionId)") { _, _ in
                transcriptReady = false
            }
            .onChange(of: isEmpty) { _, empty in
                if empty {
                    transcriptReady = false
                }
            }
        }
    }

    private var showsComposer: Bool {
        guard let conversation else { return false }
        if isEmpty && (conversation.status == .loading || conversation.status == .failed) {
            return false
        }
        return true
    }

    private var isEmpty: Bool {
        guard let conversation else { return true }
        return conversation.timeline.isEmpty
            && conversation.approvals.isEmpty
            && conversation.questions.batches.isEmpty
            && bridge.live.isEmpty
            && !bridge.isSending(
                hostId: conversation.session?.hostId ?? hostId,
                sessionId: conversation.session?.sessionId ?? sessionId
            )
            && !conversation.running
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
            .buttonStyle(.borderedProminent)
            .accessibilityIdentifier("conversation.retry")
        }
        .accessibilityIdentifier("conversation.error")
    }

    private var emptyConversation: some View {
        VStack(spacing: 12) {
            WhaleReinMarkView(size: 40)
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
        let folder = row?.workspaceName ?? "~"
        if let agent = row?.agentName, !agent.isEmpty {
            return "\(folder) · \(agent)"
        }
        return folder
    }

    // MARK: - Jump to bottom
    //
    // The control floats on the transcript canvas itself, directly above the
    // composer safe-area inset. Anchoring it inside the parent frame keeps its
    // hit-test region reliable, makes it follow any composer height for free,
    // and never changes `adjustedContentInset` when it appears or disappears.

    @ViewBuilder
    private var jumpToBottomControl: some View {
        if !transcriptNearBottom {
            Button {
                jumpNonce &+= 1
                transcriptNearBottom = true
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
                                .fill(Color(.secondaryLabel))
                                .frame(width: 9, height: 9)
                                .offset(x: -1, y: 1)
                                .accessibilityHidden(true)
                        }
                    }
                    .contentShape(Circle())
            }
            .buttonStyle(.plain)
            .transition(.scale.combined(with: .opacity))
            .accessibilityLabel(Text(L10n.conversationScrollToBottom.key))
            .accessibilityIdentifier("conversation.jumpToBottom")
        }
    }
}
