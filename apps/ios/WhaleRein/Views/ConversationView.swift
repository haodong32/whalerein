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
    var wrapCodeLines: Bool = false
    let isCached: Bool
    var onToggleReasoning: (() -> Void)? = nil
    var onToggleWrapCodeLines: (() -> Void)? = nil
    var onShowDetails: () -> Void = {}
    var onFork: () -> Void = {}

    @State private var composerFocused = false
    @State private var transcriptNearBottom = true
    @State private var hasUnreadBelow = false
    @State private var transcriptReady = false
    @State private var jumpNonce = 0
    @State private var composerHeight: CGFloat = 0
    @State private var visiblePresentation: SessionConnectionPresentation?
    @State private var syncingGracePending = false

    /// Brief grace before surfacing "Syncing" when dropping straight from a
    /// healthy state (e.g. short background return over a retained WebSocket),
    /// so sub-400ms syncs do not flash the subtitle.
    static let syncingSubtitleGrace: Duration = .milliseconds(400)

    private var conversation: ConversationSnapshot? {
        guard let current = bridge.conversation,
              current.session?.hostId == hostId,
              current.session?.sessionId == sessionId
        else { return nil }
        return current
    }

    /// Core resolves the title from the visible switcher row, the detail read
    /// and the persisted last session; the navigation title captured when the
    /// conversation opened is only the pre-snapshot fallback.
    var resolvedTitle: String {
        conversation?.title ?? sessionTitle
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
                        focused: $composerFocused
                    )
                    .modifier(ComposerBackdropModifier())
                    .opacity(isEmpty || transcriptReady ? 1 : 0)
                    .allowsHitTesting(isEmpty || transcriptReady)
                    .onGeometryChange(for: CGFloat.self) { proxy in
                        proxy.size.height
                    } action: { height in
                        composerHeight = height
                    }
                }
            }
            .task { StreamMarkdownEngine.warmUp() }
            .task(id: conversation?.connectionPresentation) {
                let incoming = conversation?.connectionPresentation
                guard let incoming else {
                    syncingGracePending = false
                    visiblePresentation = nil
                    return
                }
                if Self.shouldDeferSyncingSubtitle(from: visiblePresentation, to: incoming) {
                    syncingGracePending = true
                    _ = try? await Task.sleep(for: Self.syncingSubtitleGrace)
                    guard !Task.isCancelled else { return }
                    syncingGracePending = false
                    visiblePresentation = incoming
                } else {
                    syncingGracePending = false
                    visiblePresentation = incoming
                }
            }
            .navigationTitle(resolvedTitle)
            .inlineNavigationTitle()
            .navigationSubtitleIfPresent(subtitle)
            .toolbarTitleMenu {
                ConversationTitleMenuContent(
                    canFork: canFork,
                    reasoningVisible: reasoningVisible,
                    wrapCodeLines: wrapCodeLines,
                    onShowDetails: onShowDetails,
                    onFork: onFork,
                    onToggleReasoning: onToggleReasoning,
                    onToggleWrapCodeLines: onToggleWrapCodeLines
                )
            }
    }

    private var canFork: Bool {
        conversation?.canFork == true
    }

    // MARK: - Passive connection readout

    static func shouldDeferSyncingSubtitle(
        from current: SessionConnectionPresentation?,
        to next: SessionConnectionPresentation
    ) -> Bool {
        guard case .syncing = next else { return false }
        switch current {
        case .healthy, .degraded:
            return true
        default:
            return false
        }
    }

    static func resolvedSteadySubtitle(agentName: String?, hostDisplayName: String?) -> String? {
        if let name = agentName?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
            return name
        }
        if let host = hostDisplayName?.trimmingCharacters(in: .whitespacesAndNewlines), !host.isEmpty {
            return host
        }
        return nil
    }

    private var subtitle: String? {
        guard let conversation else {
            // Before the page's own snapshot exists there is no conversation
            // business state to project, so the transport readout comes from the
            // typed Host connection in the shell projection. This is presentation
            // for a page that is still opening, not a re-derived decision.
            let host = bridge.shell?.hosts.first(where: { $0.hostId == hostId })
            if host?.connection == .connected {
                return Self.resolvedSteadySubtitle(agentName: nil, hostDisplayName: host?.displayName)
            }
            return L10nKey.conversationConnecting.string
        }
        let displayed = syncingGracePending
            ? (visiblePresentation ?? conversation.connectionPresentation)
            : conversation.connectionPresentation
        let hostDisplayName = bridge.shell?.hosts.first(where: { $0.hostId == hostId })?.displayName
        switch displayed {
        case .healthy, .degraded:
            // Keep a steady two-line header on both single-Agent and multi-Agent
            // Hosts so transient Syncing/Reconnecting states swap subtitle text
            // in place without vertically shifting the navigation title.
            return Self.resolvedSteadySubtitle(
                agentName: conversation.agentName,
                hostDisplayName: hostDisplayName
            )
        case .syncing:
            return L10n.conversationConnectionSyncing.string
        case .connecting:
            return L10nKey.conversationConnectionConnecting.string
        case .reconnecting:
            return L10nKey.conversationConnectionReconnecting.string
        case .hostOffline:
            return L10nKey.conversationOfflineHost.string
        case .agentOffline(let name):
            if let name, !name.isEmpty {
                return "\(name) \(L10nKey.sessionsAgentOffline.string)"
            }
            return L10nKey.conversationOfflineAgent.string
        case .terminal(let code):
            if code == "session_deleted" {
                return L10nKey.conversationConnectionTerminal.string
            }
            return L10nKey.hostConnectionErrorKey(for: code).string
        }
    }


    // MARK: - Canvas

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
                    bridge: bridge, reasoningVisible: reasoningVisible,
                    wrapCodeLines: wrapCodeLines,
                    hostId: hostId, sessionId: sessionId,
                    scrollToBottomTrigger: bridge.scrollToBottomNonce + jumpNonce,
                    bottomContentInset: showsComposer ? composerHeight : 0,
                    isNearBottom: $transcriptNearBottom, hasUnreadBelow: $hasUnreadBelow,
                    onInitialLayoutReady: markTranscriptReady,
                    onReuseInComposer: reuseInComposer
                )
                if !transcriptReady { loadingIndicator }
            }
            .onChange(of: "\(hostId)/\(sessionId)") { _, _ in transcriptReady = false }
        }
    }

    /// "Edit in Composer" on a user message: seed the draft, persist it through
    /// Core's debounced save, and focus the input. Draft ownership stays in Core.
    private func reuseInComposer(_ text: String) {
        bridge.draftText = text
        bridge.saveDraftDebounced()
        composerFocused = true
    }

    private func markTranscriptReady() {
        guard !transcriptReady else { return }
        var transaction = Transaction()
        transaction.animation = nil
        withTransaction(transaction) { transcriptReady = true }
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
        let code = conversation?.error.map { $0.code } ?? .internal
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
        let folder = conversation?.workspaceName ?? "~"
        if let agent = conversation?.agentName, !agent.isEmpty {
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
