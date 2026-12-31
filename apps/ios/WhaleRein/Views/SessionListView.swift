// Main Workbench: clickable Host switcher title pill, smart Top-5 Workspace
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
    let currentSession: SessionContext?
    let onRefresh: () async -> Void
    let onSelectHost: (String) async -> Void
    let onSelect: (SessionRow) -> Void
    let onOpenSession: (String, String) -> Void
    let onDetails: (SessionRow) -> Void
    let onFork: (SessionRow) -> Void
    /// Standalone-only invitation entry. `nil` in Cloud mode, where a computer
    /// joins by signing in with the same account on the desktop Hub.
    let onAddHost: (() -> Void)?
    let onSettings: () -> Void
    /// Report a confirmed create whose sheet is gone so the root can show a
    /// retained-session notice without navigating unexpectedly.
    var onRetainedCreate: ((String, String) -> Void)? = nil
    /// Runtime activation captured for a create sheet opened from this list.
    var createLifecycle: SessionCreateLifecycle? = nil
    var createLifecycleIsCurrent: ((SessionCreateLifecycle) -> Bool)? = nil

    @State var searchText = ""
    @State var createContext: SessionCreateContext?
    @State private var showsProjectsSheet = false
    @AppStorage(WorkspacePinStorage.appStorageKey) private var pinnedCwdsRaw = ""

    var host: HostRow? {
        bridge.hosts.first { $0.hostId == bridge.selectedHostId } ?? bridge.hosts.first
    }

    var effectiveDisplayState: SessionListDisplayState {
        AppStateBridge.sessionListDisplayState(
            bridge.sessionList,
            forHostId: host?.hostId ?? bridge.selectedHostId
        )
    }

    var isSearching: Bool {
        !searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var hostsPresentation: SessionListHostsPresentation {
        SessionListPresentation.hostsOverlayState(
            hostsEmpty: bridge.hosts.isEmpty,
            loadStatus: bridge.hostsLoadStatus,
            loadError: bridge.hostsLoadError
        )
    }

    var sessionOverlay: SessionListOverlay {
        SessionListPresentation.sessionOverlayState(
            displayState: effectiveDisplayState,
            emptyReason: bridge.sessionList?.emptyReason,
            visibleRowCount: bridge.sessionRows.count,
            filterActive: bridge.agentFilter != nil || bridge.cwdFilter != nil,
            isSearching: isSearching,
            hasInlineError: AppStateBridge.inlineSessionListError(bridge.sessionList) != nil
        )
    }

    var hasArchivedControl: Bool {
        guard hostsPresentation == .content else {
            return false
        }
        return bridge.showsArchived || (sessionOverlay == .content && bridge.archivedCount > 0)
    }

    /// Pinned rows from Core's single row source; search never pins.
    var activeSessions: [SessionRow] {
        guard !isSearching else { return [] }
        return bridge.sessionRows.filter(\.pinned)
    }

    /// Recent rows minus the pinned section so every session renders once.
    var recentSessions: [SessionRow] {
        isSearching ? bridge.sessionRows : bridge.sessionRows.filter { !$0.pinned }
    }

    /// Feedback and switchable hosts for the paired-root Cloud switcher.
    var cloudSwitcher: CloudHostSwitcherPresentation {
        CloudHostSwitcherPresentation(
            cloud: cloud,
            pairedHostIds: Set(bridge.hosts.map(\.hostId))
        )
    }

    private var pinnedCwds: Set<String> {
        WorkspacePinStorage.decode(pinnedCwdsRaw)
    }

    private var selectedWorkspace: WorkspaceSummaryView? {
        guard let host,
              bridge.sessionHostId == host.hostId,
              let cwd = bridge.cwdFilter
        else { return nil }
        return bridge.sessionWorkspaces.first { $0.cwd == cwd }
    }

    private var canCreateOnCurrentHost: Bool {
        guard let host else { return false }
        return bridge.hostStatus(for: host.hostId, fallbackOnline: host.online).isOnline
            && bridge.canCreateSession(hostId: host.hostId)
    }

    private var showsAgentsAttention: Bool {
        host.map { SessionAgentsSummaryPill.shouldShow(for: bridge.sessionAgents(forHost: $0.hostId)) } ?? false
    }

    private func openCreateSheet(for hostId: String, workspace: WorkspaceSummaryView?) {
        createContext = SessionCreateContext(
            hostId: hostId,
            agentId: bridge.agentFilter ?? workspace?.instanceId,
            cwd: workspace?.cwd
        )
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
                    hostPresentation: hostPresentation,
                    cloudSwitcher: cloudSwitcher,
                    selectedWorkspace: selectedWorkspace,
                    showsArchivedControl: hasArchivedControl,
                    onSelectHost: onSelectHost,
                    onSelectAgent: { chip in Task { await bridge.setSessionAgentFilter(chip.isAll ? nil : chip.id) } },
                    onOpenDirectory: { showsProjectsSheet = true },
                    onToggleArchived: { bridge.setShowsArchived(!bridge.showsArchived) },
                    onRefresh: { Task { await onRefresh() } },
                    onAddHost: onAddHost,
                    onSettings: onSettings,
                    onCreate: { host, workspace in openCreateSheet(for: host.hostId, workspace: workspace) }
                )
            }
            .cloudDevicesSheet(cloud)
            .task(id: bridge.selectedHostId) { await prepare() }
            .sheet(isPresented: $showsProjectsSheet) {
                SessionProjectsSheetView(
                    workspaces: bridge.sessionWorkspaces,
                    selectedCwd: bridge.cwdFilter,
                    pinnedCwds: pinnedCwds,
                    canCreate: canCreateOnCurrentHost,
                    onSelectCwd: { cwd in Task { await bridge.setSessionWorkspaceFilter(cwd) } },
                    onTogglePin: { cwd in togglePin(cwd) },
                    onCreateInWorkspace: { workspace in
                        guard let host else { return }
                        openCreateSheet(for: host.hostId, workspace: workspace)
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

    private var showsWorkspaceRail: Bool {
        !isSearching
            && (effectiveDisplayState == .content || effectiveDisplayState == .empty)
            && !bridge.sessionWorkspaces.isEmpty
    }

    private var sessionListContent: some View {
        List(selection: $selectedId) {
            SessionListHeaderSection(
                hasHost: host != nil,
                hostName: host?.displayName,
                agents: host.map { bridge.sessionAgents(forHost: $0.hostId) } ?? [],
                agentChips: bridge.sessionAgentChips,
                workspaces: bridge.sessionWorkspaces,
                selectedCwd: bridge.cwdFilter,
                pinnedCwds: pinnedCwds,
                showsWorkspaceRail: showsWorkspaceRail,
                onClearAgent: { Task { await bridge.setSessionAgentFilter(nil) } },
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
                        await bridge.setSessionWorkspaceFilter(cwd)
                        await bridge.searchSessions("")
                    }
                },
                onSelect: onSelect,
                onDetails: onDetails,
                onFork: onFork,
                onRefresh: { Task { await onRefresh() } }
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
                    onRetry: { Task { await onRefresh() } },
                    onCreate: { openCreateSheet(for: $0.hostId, workspace: selectedWorkspace) }
                )
                .padding(.top, SessionListPresentation.overlayTopClearance(
                    showsAgentsAttention: showsAgentsAttention,
                    showsWorkspaceRail: showsWorkspaceRail
                ))

                SessionHostsOverlayView(
                    bridge: bridge,
                    presentation: hostsPresentation,
                    onAddHost: onAddHost,
                    onRetry: { Task { await onRefresh() } }
                )
            }
        }
        .searchable(text: $searchText, prompt: Text(L10nKey.sessionsSearch.key))
        .refreshable { await onRefresh() }
        .modifier(SessionListRefreshShortcutModifier(
            isEnabled: hostsPresentation == .content,
            onRefresh: onRefresh
        ))
        .task(id: searchText) { await submitSearch() }
    }

    private var hostPresentation: SessionConnectionPresentation {
        guard let host, bridge.sessionHostId == host.hostId else { return .connecting }
        return bridge.sessionConnectionPresentation ?? .connecting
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
        guard !Task.isCancelled else { return }
        await bridge.searchSessions(query)
    }

    private func prepare() async {
        guard let host else { return }
        let needsSupport = !bridge.createSupportKnown(hostId: host.hostId) || bridge.agents(for: host.hostId).isEmpty
        let needsRefresh = bridge.sessionHostId != host.hostId
        async let support: Void = needsSupport ? bridge.loadCreateSupport(hostId: host.hostId) : ()
        async let refresh: Void = needsRefresh ? onRefresh() : ()
        _ = await (support, refresh)
    }
}
