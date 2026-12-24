// Main Workbench: persistent Host status, Multi-Agent chips, pinned active
// sessions, and the Recent / Projects switch.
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

    enum ViewMode: String {
        case recent
        case projects
    }

    @State var searchText = ""
    @State var createContext: SessionCreateContext?
    /// The workspace scope a pushed project drill-down applied, if any. The
    /// root never sets a workspace scope, so a scope without this marker is a
    /// late dispatch from a drill-down that already popped.
    @State var activeProjectScopeCwd: String?
    @SceneStorage("sessions.viewMode") private var viewModeRaw = ViewMode.recent.rawValue

    var viewMode: ViewMode {
        ViewMode(rawValue: viewModeRaw) ?? .recent
    }

    var viewModeBinding: Binding<ViewMode> {
        Binding(
            get: { viewMode },
            set: { viewModeRaw = $0.rawValue }
        )
    }

    var host: HostRow? {
        bridge.hosts.first { $0.hostId == bridge.selectedHostId } ?? bridge.hosts.first
    }

    /// The selected Host changes before Core has published its Host-scoped
    /// rows. Treat that gap as loading instead of rendering the previous
    /// Host's row snapshot under the new Host's title.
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
        guard hostsPresentation == .content, sessionOverlay == .content else {
            return false
        }
        return bridge.archivedCount > 0 || bridge.showsArchived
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

    var body: some View {
        sessionListContent
            .navigationTitle(SessionListPresentation.hostDisplayTitle(host))
            .largeNavigationTitle()
            .toolbar {
                SessionListToolbar(
                    bridge: bridge,
                    cloud: cloud,
                    host: host,
                    cloudSwitcher: cloudSwitcher,
                    onSelectHost: onSelectHost,
                    onAddHost: onAddHost,
                    onSettings: onSettings,
                    onCreate: { createContext = SessionCreateContext(hostId: $0.hostId) }
                )
            }
            .cloudDevicesSheet(cloud)
            .task(id: bridge.selectedHostId) { await prepare() }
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
                hostPresentation: hostPresentation,
                chips: bridge.sessionAgentChips,
                showsAgentChips: bridge.isMultiAgent
                    && effectiveDisplayState == .content
                    && !isSearching,
                showsModePicker: !isSearching && effectiveDisplayState == .content,
                viewMode: viewModeBinding,
                onSelectAgent: { chip in
                    Task { await bridge.setSessionAgentFilter(chip.isAll ? nil : chip.id) }
                }
            )
            SessionListCloudFeedbackSection(
                feedback: cloudSwitcher.feedback,
                onManageDevices: { cloud?.directory.openDevicesSheet() }
            )
            SessionListContentSectionsView(
                bridge: bridge,
                displayState: effectiveDisplayState,
                isSearching: isSearching,
                viewMode: viewMode,
                activeSessions: activeSessions,
                recentSessions: recentSessions,
                multiAgent: bridge.isMultiAgent && bridge.agentFilter == nil,
                selectedId: $selectedId,
                activeProjectScopeCwd: $activeProjectScopeCwd,
                createContext: $createContext,
                onSelect: onSelect,
                onDetails: onDetails,
                onFork: onFork,
                onRefresh: { Task { await onRefresh() } }
            )
            SessionListStateSection(
                bridge: bridge,
                host: host,
                hostsPresentation: hostsPresentation,
                overlay: sessionOverlay,
                searchText: searchText,
                onRetry: { Task { await onRefresh() } },
                onCreate: { createContext = SessionCreateContext(hostId: $0.hostId) }
            )
            if hasArchivedControl {
                SessionListArchivedSection(
                    showsArchived: bridge.showsArchived,
                    archivedCount: bridge.archivedCount,
                    onToggle: { bridge.setShowsArchived(!bridge.showsArchived) }
                )
            }
        }
        .listStyle(.insetGrouped)
        .listSectionSpacing(.compact)
        .contentMargins(.top, 4, for: .scrollContent)
        .overlay {
            SessionHostsOverlayView(
                bridge: bridge,
                presentation: hostsPresentation,
                onAddHost: onAddHost,
                onRetry: { Task { await onRefresh() } }
            )
        }
        .searchable(text: $searchText, prompt: Text(L10nKey.sessionsSearch.key))
        .refreshable { await onRefresh() }
        .background {
            // `⌘+R` mirrors pull-to-refresh. The control is zero-sized and
            // transparent: it exists only to own the hardware-keyboard
            // shortcut, and it is absent while a Host overlay makes refreshing
            // meaningless.
            if hostsPresentation == .content {
                Button(L10n.commonRetry.key) {
                    Task { await onRefresh() }
                }
                .keyboardShortcut("r", modifiers: .command)
                .frame(width: 0, height: 0)
                .opacity(0)
                .accessibilityHidden(true)
            }
        }
        .task(id: searchText) { await submitSearch() }
        .onAppear {
            // The root list is the visible screen again, so no project
            // drill-down owns a workspace scope any more.
            activeProjectScopeCwd = nil
            clearProjectFilterIfNeeded()
        }
        .onChange(of: bridge.cwdFilter) { _, _ in clearProjectFilterIfNeeded() }
        .onChange(of: activeProjectScopeCwd) { _, scope in
            guard scope == nil else { return }
            clearProjectFilterIfNeeded()
        }
    }

    /// Connection badge for the selected Host. The loaded list owns the
    /// projected badge; while Core still lists another Host the header shows
    /// the opening state instead of guessing.
    private var hostPresentation: SessionConnectionPresentation {
        guard let host, bridge.sessionHostId == host.hostId else { return .connecting }
        return bridge.sessionConnectionPresentation ?? .connecting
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
        async let support: Void = loadCreateSupportIfNeeded(hostId: host.hostId)
        async let refresh: Void = refreshSessionsIfNeeded(hostId: host.hostId)
        _ = await (support, refresh)
        guard !Task.isCancelled else { return }
        if selectedId == nil, let active = currentSession, active.hostId == host.hostId {
            selectedId = "\(active.hostId)/\(active.sessionId)"
        }
    }

    private func loadCreateSupportIfNeeded(hostId: String) async {
        guard !bridge.createSupportKnown(hostId: hostId) || bridge.agents(for: hostId).isEmpty else {
            return
        }
        await bridge.loadCreateSupport(hostId: hostId)
    }

    private func refreshSessionsIfNeeded(hostId: String) async {
        guard bridge.sessionHostId != hostId else { return }
        await onRefresh()
    }

    /// Clear a project scope left by `ProjectSessionsView` when the root list is
    /// shown again, or a late one that lands after the drill-down popped. Core
    /// reloads page 1 for the unfiltered list.
    private func clearProjectFilterIfNeeded() {
        guard SessionListPresentation.shouldClearProjectScope(
            cwdFilter: bridge.cwdFilter,
            activeProjectScopeCwd: activeProjectScopeCwd,
            listHostId: bridge.sessionHostId,
            rootHostId: host?.hostId
        ) else { return }
        Task { await bridge.setSessionWorkspaceFilter(nil) }
    }
}

struct SessionCreateContext: Identifiable {
    let hostId: String
    /// Explicit project/workspace folder context, when the sheet was opened
    /// from a project row. It wins over Core's remembered choice.
    var agentId: String? = nil
    var cwd: String? = nil
    var id: String { "\(hostId)/\(agentId ?? "")/\(cwd ?? "")" }
}
