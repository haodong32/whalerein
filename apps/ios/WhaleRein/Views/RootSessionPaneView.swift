// The paired workbench: session-list sidebar, conversation detail column, the
// root toolbar and the list selection/Host reconciliation handling. The
// sequencing behind every callback lives in `RootFlowPresentation`; this view
// only wires it to the surfaces it renders.

import SwiftUI
import WhaleReinMobile

struct RootSessionPaneView: View {
    let runtime: AppRuntime
    var app: AppRuntime { runtime }

    @Environment(\.horizontalSizeClass) private var horizontalSizeClass
    @State private var selectedSessionId: String?
    @State private var columnVisibility: NavigationSplitViewVisibility = .all
    @AppStorage(MarkdownPreferences.wrapCodeLinesKey) private var wrapCodeLines = false

    private var actions: RootFlowPresentation {
        RootFlowPresentation(app: app)
    }

    var body: some View {
        NavigationSplitView(columnVisibility: $columnVisibility) {
            if let bridge = app.bridge {
                SessionListView(
                    bridge: bridge,
                    cloud: app.cloudSignIn,
                    selectedId: $selectedSessionId,
                    currentSession: app.conversation.map {
                        SessionContext(hostId: $0.hostId, sessionId: $0.sessionId)
                    },
                    onRefresh: { await actions.refreshSwitcher() },
                    onSelectHost: { await actions.selectHost($0) },
                    onSelect: { actions.open($0) },
                    onOpenSession: { hostId, sessionId in
                        actions.openSession(hostId: hostId, sessionId: sessionId)
                    },
                    onDetails: {
                        actions.showDetails(hostId: $0.hostId, sessionId: $0.sessionId)
                    },
                    onFork: { actions.startFork(hostId: $0.hostId, sessionId: $0.sessionId) },
                    onAddHost: actions.standaloneAddHostAction,
                    onSettings: { actions.openSettings() },
                    onRetainedCreate: { hostId, sessionId in
                        actions.reportRetainedCreate(hostId: hostId, sessionId: sessionId)
                    },
                    createLifecycle: actions.currentCreateLifecycle,
                    createLifecycleIsCurrent: { lifecycle in
                        actions.createLifecycleIsCurrent(lifecycle)
                    }
                )
                .id(app.activationGeneration)
            }
        } detail: {
            conversationContent
                .toolbar { conversationToolbar }
        }
        .navigationSplitViewStyle(.balanced)
        .onAppear {
            if let active = app.conversation {
                selectedSessionId = "\(active.hostId)/\(active.sessionId)"
            }
        }
        .onChange(of: app.conversation) { _, active in
            selectedSessionId = active.map { "\($0.hostId)/\($0.sessionId)" }
        }
        .onChange(of: selectedSessionId) { _, value in
            handleSelection(value)
        }
        .modifier(HostListReconciliationModifier(runtime: app))
    }

    private var currentScopedId: String? {
        guard let active = app.conversation else { return nil }
        return "\(active.hostId)/\(active.sessionId)"
    }

    /// A list selection opens the row by identity; clearing it closes the open
    /// conversation so the detail column returns to the placeholder.
    private func handleSelection(_ value: String?) {
        guard let value else {
            if app.conversation != nil {
                app.closeConversation()
            }
            return
        }
        guard value != currentScopedId,
              let row = app.bridge?.sessionRows.first(where: { "\($0.hostId)/\($0.sessionId)" == value })
        else { return }
        actions.open(row)
    }

    @ToolbarContentBuilder
    private var conversationToolbar: some ToolbarContent {
        if let attention = nextAttentionSession {
            ToolbarItem(placement: .topBarTrailing) {
                if horizontalSizeClass == .regular {
                    Button {
                        actions.openAttentionSession(attention)
                    } label: {
                        HStack(spacing: 4) {
                            Image(systemName: "bell.badge.fill")
                            Text(L10n.conversationAttentionNeedsReview.key)
                                .lineLimit(1)
                                .fixedSize()
                        }
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.orange)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 5)
                        .background(Color.orange.opacity(0.15), in: Capsule())
                        .contentShape(Capsule())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(Text(L10n.conversationAttentionNeedsReview.key))
                    .accessibilityHint(Text(verbatim: attention.title))
                    .accessibilityIdentifier("conversation.nextReview")
                } else {
                    Button {
                        actions.openAttentionSession(attention)
                    } label: {
                        Image(systemName: "bell.badge.fill")
                            .foregroundStyle(.orange)
                    }
                    .accessibilityLabel(Text(L10n.conversationAttentionNeedsReview.key))
                    .accessibilityHint(Text(verbatim: attention.title))
                    .accessibilityIdentifier("conversation.nextReview")
                }
            }
        }
        if let hostId = actions.createTargetHostId, app.bridge?.canCreateSession(hostId: hostId) == true {
            ToolbarItem(placement: .topBarTrailing) {
                Button {
                    actions.presentCreateSheet(hostId: hostId)
                } label: {
                    Image(systemName: "square.and.pencil")
                }
                .accessibilityLabel(Text(L10n.sessionsCreateTitle.key))
                .accessibilityIdentifier("conversation.create")
            }
        }
    }

    /// Another session of the active Host that Core projects as waiting on the
    /// user. Read only from the open conversation snapshot: the timeline screen
    /// never joins the session list for it.
    private var nextAttentionSession: AttentionSessionTarget? {
        app.bridge?.conversation?.nextAttentionSession
    }

    @ViewBuilder
    private var conversationContent: some View {
        if let active = app.conversation, let bridge = app.bridge {
            ConversationView(
                bridge: bridge,
                hostId: active.hostId,
                sessionId: active.sessionId,
                sessionTitle: active.title,
                reasoningVisible: app.reasoningVisible,
                wrapCodeLines: wrapCodeLines,
                isCached: app.isOfflineCached,
                onToggleReasoning: { app.setReasoningVisible(!app.reasoningVisible) },
                onToggleWrapCodeLines: { wrapCodeLines.toggle() },
                onShowDetails: {
                    actions.showDetails(hostId: active.hostId, sessionId: active.sessionId)
                },
                onFork: {
                    actions.startFork(hostId: active.hostId, sessionId: active.sessionId)
                }
            )
            .id("\(active.hostId)/\(active.sessionId)")
        } else {
            ConversationRootPlaceholderView(app: app)
        }
    }
}

/// Re-runs the normal switcher reconciliation when an authoritative Host list
/// removes the active conversation's or selected Host's identity.
struct HostListReconciliationModifier: ViewModifier {
    let runtime: AppRuntime

    func body(content: Content) -> some View {
        content.onChange(of: runtime.bridge?.hosts.map(\.hostId)) { _, hostIds in
            guard let hostIds, runtime.bridge?.hostsLoadStatus == .ready else { return }
            let activeHostRemoved = runtime.conversation.map {
                !hostIds.contains($0.hostId)
            } ?? false
            let selectedHostRemoved = runtime.selectedHostId.map {
                !hostIds.contains($0)
            } ?? false
            guard activeHostRemoved || selectedHostRemoved else { return }
            Task { await runtime.refreshSwitcher() }
        }
    }
}
