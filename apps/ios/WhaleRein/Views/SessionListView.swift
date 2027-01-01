// Main Workbench: clickable Host switcher title pill, smart Top-N Workspace
// Rail with fixed directory sheet anchor, attention-first active sessions,
// and context-aware compose.
//
// Every list decision (rows, workspaces, filters, pagination, display state) is
// owned by Core's `SessionListStore`; this screen composes the header, content
// and state views that render that snapshot directly.

import SwiftUI
import WhaleReinMobile

struct SessionListView: View {
    let bridge: AppStateBridge
    let cloud: CloudSignInModel?
    @Binding var selectedId: String?
    let onRefresh: () async -> Void
    let onSelectHost: (String) async -> Void
    let onSelect: (SessionRow) -> Void
    let onOpenSession: (String, String) -> Void
    let onDetails: (SessionRow) -> Void
    let onFork: (SessionRow) -> Void
    let onAddHost: (() -> Void)?
    let onSettings: () -> Void
    var onRetainedCreate: ((String, String) -> Void)? = nil
    var createLifecycle: SessionCreateLifecycle? = nil
    var createLifecycleIsCurrent: ((SessionCreateLifecycle) -> Bool)? = nil

    @State var searchText = ""
    @State var createContext: SessionCreateContext?
    @State private var showsProjectsSheet = false
    @State private var showsAgentsSheet = false
    @State private var pendingCreateWorkspace: WorkspaceSummaryView?
    @AppStorage(WorkspacePinStorage.appStorageKey) private var pinnedCwdsRaw = ""
    @ScaledMetric(relativeTo: .subheadline) private var clearanceScale: CGFloat = 1

    var host: HostRow? {
        bridge.hosts.first { $0.hostId == bridge.selectedHostId } ?? bridge.hosts.first
    }

    var effectiveDisplayState: SessionListDisplayState {
        AppStateBridge.sessionListDisplayState(bridge.sessionList, forHostId: host?.hostId ?? bridge.selectedHostId)
    }

    var isSearching: Bool { !searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }

    var hostsPresentation: SessionListHostsPresentation {
        SessionListPresentation.hostsOverlayState(
            hostsEmpty: bridge.hosts.isEmpty,
            loadStatus: bridge.hostsLoadStatus,
            loadError: bridge.hostsLoadError
        )
    }

    var sessionOverlay: SessionListOverlay {
        let base = SessionListPresentation.sessionOverlayState(
            displayState: effectiveDisplayState,
            emptyReason: bridge.sessionList?.emptyReason,
            visibleRowCount: bridge.sessionRows.count,
            filterActive: bridge.agentFilter != nil || bridge.cwdFilter != nil,
            isSearching: isSearching,
            hasInlineError: AppStateBridge.inlineSessionListError(bridge.sessionList) != nil
        )
        if base == .searchEmpty,
           !WorkspaceAppearance.matching(bridge.sessionWorkspaces, query: searchText, limit: 1).isEmpty {
            return .content
        }
        return base
    }

    var hasArchivedControl: Bool {
        SessionListPresentation.showsArchivedControl(
            hostsPresentation: hostsPresentation,
            sessionOverlay: sessionOverlay,
            showsArchived: bridge.showsArchived,
            archivedCount: bridge.archivedCount
        )
    }

    var activeSessions: [SessionRow] { isSearching ? [] : bridge.sessionRows.filter(\.pinned) }
    var recentSessions: [SessionRow] { isSearching ? bridge.sessionRows : bridge.sessionRows.filter { !$0.pinned } }

    var cloudSwitcher: CloudHostSwitcherPresentation {
        CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: Set(bridge.hosts.map(\.hostId)))
    }

    private var pinnedCwds: Set<String> { WorkspacePinStorage.decode(pinnedCwdsRaw) }

    private var selectedWorkspace: WorkspaceSummaryView? {
        guard let host, bridge.sessionHostId == host.hostId, let cwd = bridge.cwdFilter else { return nil }
        return WorkspaceAppearance.deduplicatedByCwd(bridge.sessionWorkspaces).first { $0.cwd == cwd }
    }

    private var needsConfirmationCwds: Set<String> {
        Set(bridge.sessionRows.compactMap { $0.status == .needsConfirmation ? $0.cwd : nil })
    }

    private var canCreateOnCurrentHost: Bool {
        guard let host, hostsPresentation == .content,
              ![.loading, .failed, .noEnabledAgents].contains(sessionOverlay)
        else { return false }
        return bridge.hostStatus(for: host.hostId, fallbackOnline: host.online).isOnline
            && bridge.canCreateSession(hostId: host.hostId)
    }

    private var showsAgentsAttention: Bool {
        host.map { SessionAgentsSummaryPill.shouldShow(for: bridge.sessionAgents(forHost: $0.hostId)) } ?? false
    }

    private var showsListHeaderState: Bool {
        effectiveDisplayState == .content || effectiveDisplayState == .empty
    }

    private var showsAgentSwitcher: Bool {
        showsListHeaderState && bridge.isMultiAgent && !bridge.sessionAgentChips.isEmpty
            && (!isSearching || bridge.agentFilter != nil)
    }

    private var showsWorkspaceRail: Bool { !isSearching && showsListHeaderState && !bridge.sessionWorkspaces.isEmpty }

    private var hostPresentation: SessionConnectionPresentation {
        guard let host, bridge.sessionHostId == host.hostId else { return .connecting }
        return bridge.sessionConnectionPresentation ?? .connecting
    }

    private func openCreateSheet(for hostId: String, workspace: WorkspaceSummaryView?) {
        createContext = SessionCreateContext(hostId: hostId, agentId: bridge.agentFilter ?? workspace?.instanceId, cwd: workspace?.cwd)
    }

    var body: some View {
        sessionListContent
            .navigationTitle("")
            .inlineNavigationTitle()
            .toolbar {
                SessionListToolbar(
                    bridge: bridge,
                    cloud: cloud,
                    host: host,
                    hostsPresentation: hostsPresentation,
                    hostPresentation: hostPresentation,
                    cloudSwitcher: cloudSwitcher,
                    selectedWorkspace: selectedWorkspace,
                    canCreate: canCreateOnCurrentHost,
                    showsArchivedControl: hasArchivedControl,
                    onSelectHost: onSelectHost,
                    onOpenDirectory: { showsProjectsSheet = true },
                    onToggleArchived: { bridge.setShowsArchived(!bridge.showsArchived) },
                    onRefresh: { Task { await refreshList() } },
                    onAddHost: onAddHost,
                    onSettings: onSettings,
                    onCreate: { host, workspace in openCreateSheet(for: host.hostId, workspace: workspace) }
                )
            }
            .cloudDevicesSheet(cloud)
            .task(id: bridge.selectedHostId) { await prepare() }
            .modifier(SessionListCreateSupportReconcileModifier(bridge: bridge, hostId: host?.hostId))
            .sheet(isPresented: $showsAgentsSheet) {
                HostAgentsSheetView(
                    hostName: host?.displayName,
                    agents: host.map { bridge.sessionAgents(forHost: $0.hostId) } ?? []
                )
            }
            .sheet(isPresented: $showsProjectsSheet, onDismiss: {
                guard let workspace = pendingCreateWorkspace, let host else { return }
                pendingCreateWorkspace = nil
                openCreateSheet(for: host.hostId, workspace: workspace)
            }) {
                SessionProjectsSheetView(
                    workspaces: bridge.sessionWorkspaces,
                    selectedCwd: bridge.cwdFilter,
                    pinnedCwds: pinnedCwds,
                    canCreate: canCreateOnCurrentHost,
                    onSelectCwd: { cwd in Task { await bridge.setSessionWorkspaceFilter(cwd) } },
                    onTogglePin: { cwd in togglePin(cwd) },
                    onCreateInWorkspace: { workspace in
                        pendingCreateWorkspace = workspace
                        showsProjectsSheet = false
                    }
                )
            }
            .sheet(item: $createContext) { context in
                SessionCreateView(
                    hostId: context.hostId,
                    initialAgentId: context.agentId,
                    initialCwd: context.cwd,
                    bridge: bridge,
                    openConversation: onOpenSession,
                    onRetainedResult: onRetainedCreate,
                    lifecycle: createLifecycle,
                    lifecycleIsCurrent: createLifecycleIsCurrent
                )
            }
    }

    private var sessionListContent: some View {
        List(selection: $selectedId) {
            SessionListHeaderSection(
                hasHost: host != nil,
                hostName: host?.displayName,
                agents: host.map { bridge.sessionAgents(forHost: $0.hostId) } ?? [],
                agentChips: bridge.sessionAgentChips,
                showsAgentSwitcher: showsAgentSwitcher,
                workspaces: bridge.sessionWorkspaces,
                selectedCwd: bridge.cwdFilter,
                pinnedCwds: pinnedCwds,
                needsConfirmationCwds: needsConfirmationCwds,
                showsWorkspaceRail: showsWorkspaceRail,
                onOpenAgentsSheet: { showsAgentsSheet = true },
                onSelectAgent: { chip in Task { await bridge.setSessionAgentFilter(chip.isAll ? nil : chip.id) } },
                onSelectCwd: { cwd in Task { await bridge.setSessionWorkspaceFilter(cwd) } },
                onOpenDirectory: { showsProjectsSheet = true }
            )
            SessionListCloudFeedbackSection(
                feedback: cloudSwitcher.feedback,
                onManageDevices: { cloud?.directory.openDevicesSheet() }
            )
            SessionListContentSectionsView(
                bridge: bridge,
                displayState: effectiveDisplayState,
                isSearching: isSearching,
                searchText: searchText,
                activeSessions: activeSessions,
                recentSessions: recentSessions,
                multiAgent: bridge.isMultiAgent && bridge.agentFilter == nil,
                hidesWorkspaceName: bridge.cwdFilter != nil && !isSearching,
                onSelectWorkspaceFromSearch: { cwd in
                    searchText = ""
                    Task {
                        await bridge.searchSessions("")
                        await bridge.setSessionWorkspaceFilter(cwd)
                    }
                },
                onSelect: onSelect,
                onDetails: onDetails,
                onFork: onFork,
                onRefresh: { Task { await refreshList() } }
            )
        }
        .listStyle(.insetGrouped)
        .listSectionSpacing(.compact)
        .scrollContentBackground(.hidden)
        .background(Color(.systemGroupedBackground))
        .contentMargins(.top, 2, for: .scrollContent)
        .overlay {
            ZStack {
                SessionListStateSection(
                    bridge: bridge,
                    host: host,
                    hostsPresentation: hostsPresentation,
                    overlay: sessionOverlay,
                    searchText: searchText,
                    onRetry: { Task { await refreshList() } },
                    onCreate: { openCreateSheet(for: $0.hostId, workspace: selectedWorkspace) }
                )
                .padding(.top, SessionListPresentation.overlayTopClearance(
                    showsAgentsAttention: showsAgentsAttention,
                    showsWorkspaceRail: showsWorkspaceRail,
                    showsAgentSwitcher: showsAgentSwitcher
                ) * max(1, clearanceScale))

                SessionHostsOverlayView(
                    bridge: bridge,
                    presentation: hostsPresentation,
                    onAddHost: onAddHost,
                    onRetry: { Task { await refreshList() } }
                )
            }
        }
        .modifier(SessionListSearchableModifier(isEnabled: hostsPresentation == .content, text: $searchText))
        .refreshable { await refreshList() }
        .modifier(SessionListRefreshShortcutModifier(isEnabled: hostsPresentation == .content, onRefresh: { await refreshList() }))
        .task(id: searchText) { await submitSearch() }
    }

    private func togglePin(_ cwd: String) {
        var next = pinnedCwds
        if next.contains(cwd) { next.remove(cwd) } else { next.insert(cwd) }
        pinnedCwdsRaw = WorkspacePinStorage.encode(next)
    }

    private func submitSearch() async {
        let query = searchText
        guard query != bridge.sessionQuery else { return }
        try? await Task.sleep(for: .milliseconds(180))
        guard !Task.isCancelled, query != bridge.sessionQuery else { return }
        await bridge.searchSessions(query)
    }

    private func prepare() async {
        guard let host else { return }
        async let support: Void = SessionCreatePresentation.loadCreateSupport(bridge: bridge, hostId: host.hostId)
        async let refresh: Void = bridge.sessionHostId != host.hostId ? onRefresh() : ()
        _ = await (support, refresh)
    }

    /// Refresh the page and reconcile create support through the shared list coordinator.
    private func refreshList() async {
        await SessionListPresentation.refreshList(bridge: bridge, hostId: host?.hostId, refresh: onRefresh)
    }
}
