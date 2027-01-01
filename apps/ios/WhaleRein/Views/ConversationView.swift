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
    @State private var attachExpanded = false
    @State private var showsRemoteBrowser = false
    @State private var remoteBrowserSeedsDraftCards = false
    @State private var intake = ComposerAttachmentIntake()
    @State private var transcriptNearBottom = true
    @State private var hasUnreadBelow = false
    @State private var readySessionKey: String?
    @State private var jumpNonce = 0

    private var sessionKey: String { "\(hostId)/\(sessionId)" }
    private var isTranscriptReady: Bool { readySessionKey == sessionKey }
    @State private var composerHeight: CGFloat = 0
    @State private var visiblePresentation: SessionConnectionPresentation?
    @State private var syncingGracePending = false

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
            .overlay(alignment: .bottom) {
                // Centered above the composer so the floating control never
                // collides with right-aligned user bubbles.
                jumpToBottomControl
                    .padding(.bottom, 10)
                    .animation(.snappy(duration: 0.2), value: transcriptNearBottom)
            }
            .safeAreaInset(edge: .bottom, spacing: 0) {
                if showsComposer {
                    ComposerView(
                        bridge: bridge,
                        hostId: hostId,
                        sessionId: sessionId,
                        isCached: isCached,
                        focused: $composerFocused,
                        attachExpanded: $attachExpanded,
                        showsRemoteBrowser: $showsRemoteBrowser,
                        remoteBrowserSeedsDraftCards: $remoteBrowserSeedsDraftCards,
                        intake: intake
                    )
                    .modifier(ComposerBackdropModifier())
                    .opacity(isEmpty || isTranscriptReady ? 1 : 0)
                    .allowsHitTesting(isEmpty || isTranscriptReady)
                    .onGeometryChange(for: CGFloat.self) { proxy in
                        proxy.size.height
                    } action: { height in
                        composerHeight = height
                    }
                }
            }
            .modifier(ConversationAttachOverlayModifier(
                bridge: bridge,
                hostId: hostId,
                isHostOnline: availabilityPresentation.isHostOnlineForPicker,
                composerHeight: composerHeight,
                attachExpanded: $attachExpanded,
                composerFocused: $composerFocused,
                showsRemoteBrowser: $showsRemoteBrowser,
                remoteBrowserSeedsDraftCards: $remoteBrowserSeedsDraftCards,
                intake: intake
            ))
            .task { StreamMarkdownEngine.warmUp() }
            .onChange(of: sessionKey) { _, _ in
                syncingGracePending = false
                visiblePresentation = nil
                transcriptNearBottom = true
                hasUnreadBelow = false
            }
            .task(id: conversation?.connectionPresentation) {
                let incoming = conversation?.connectionPresentation
                guard let incoming else {
                    syncingGracePending = false
                    visiblePresentation = nil
                    return
                }
                if ConversationSubtitlePresentation.shouldDeferSyncing(from: visiblePresentation, to: incoming) {
                    syncingGracePending = true
                    _ = try? await Task.sleep(for: ConversationSubtitlePresentation.syncingGrace)
                    guard !Task.isCancelled else { return }
                }
                syncingGracePending = false
                visiblePresentation = incoming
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

    private var canFork: Bool { conversation?.canFork == true }

    private var availabilityPresentation: ConversationAvailabilityPresentation {
        .project(availability: conversation?.availability, agentName: conversation?.agentName, error: conversation?.error)
    }

    // MARK: - Passive connection readout

    private var subtitle: String? {
        let host = bridge.shell?.hosts.first(where: { $0.hostId == hostId })
        guard let conversation else {
            if host?.connection == .connected {
                return ConversationSubtitlePresentation.steadySubtitle(
                    agentName: nil,
                    hostDisplayName: host?.displayName
                )
            }
            return L10nKey.conversationConnecting.string
        }
        let displayed = ConversationSubtitlePresentation.displayedPresentation(
            current: visiblePresentation,
            incoming: conversation.connectionPresentation,
            gracePending: syncingGracePending
        )
        return ConversationSubtitlePresentation.text(
            presentation: displayed,
            agentName: conversation.agentName,
            hostDisplayName: host?.displayName
        )
    }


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
            let currentSessionKey = sessionKey
            ZStack {
                ConversationTranscriptView(
                    bridge: bridge, reasoningVisible: reasoningVisible,
                    wrapCodeLines: wrapCodeLines,
                    hostId: hostId, sessionId: sessionId,
                    scrollToBottomTrigger: bridge.scrollToBottomNonce + jumpNonce,
                    bottomContentInset: showsComposer ? composerHeight : 0,
                    isNearBottom: $transcriptNearBottom, hasUnreadBelow: $hasUnreadBelow,
                    onInitialLayoutReady: { markTranscriptReady(for: currentSessionKey) },
                    onReuseInComposer: reuseInComposer,
                    onDismissKeyboard: { if composerFocused { composerFocused = false } }
                )
                if !isTranscriptReady { loadingIndicator }
            }
        }
    }

    /// "Edit in Composer" on a user message: seed the draft, persist it through
    /// Core's debounced save, and focus the input. Draft ownership stays in Core.
    private func reuseInComposer(_ text: String) {
        bridge.draftText = text
        bridge.saveDraftDebounced()
        composerFocused = true
    }

    private func markTranscriptReady(for key: String) {
        guard key == sessionKey, readySessionKey != key else { return }
        var transaction = Transaction()
        transaction.animation = nil
        withTransaction(transaction) { readySessionKey = key }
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
        let symbol = ConversationAvailabilityPresentation.errorSymbol(for: code)
        return ContentUnavailableView {
            Label(L10n.commonError.key, systemImage: symbol)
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
            if let context = emptyContext {
                Text(verbatim: context)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .padding(.horizontal, 24)
            }
            Text(L10n.conversationEmptyPrompt.key)
                .font(.headline)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .contentShape(Rectangle())
        .task(id: sessionKey) { markTranscriptReady(for: sessionKey) }
        .onTapGesture { composerFocused.toggle() }
        .accessibilityIdentifier("conversation.empty")
    }

    private var emptyContext: String? {
        let folder = conversation?.workspaceName?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let agent = conversation?.agentName?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if !folder.isEmpty && !agent.isEmpty { return "\(folder) · \(agent)" }
        if !folder.isEmpty { return folder }
        if !agent.isEmpty { return agent }
        return nil
    }

    @ViewBuilder
    private var jumpToBottomControl: some View {
        if !transcriptNearBottom && !isEmpty && isTranscriptReady {
            ConversationJumpToBottomButton(hasUnreadBelow: hasUnreadBelow) {
                jumpNonce &+= 1
                transcriptNearBottom = true
                hasUnreadBelow = false
            }
        }
    }
}
