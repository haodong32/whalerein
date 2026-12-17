// Main Workbench: persistent Host status, Multi-Agent chips, pinned active
// sessions, and the Recent / Projects switch.
//
// Every list decision (rows, workspaces, filters, pagination, display state) is
// owned by Core's `SessionListStore`; this view renders that snapshot directly.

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
    let onDetails: (SessionRow) -> Void
    let onFork: (SessionRow) -> Void
    /// Standalone-only invitation entry. `nil` in Cloud mode, where a computer
    /// joins by signing in with the same account on the desktop Hub.
    let onAddHost: (() -> Void)?
    let onSettings: () -> Void

    enum ViewMode: String {
        case recent
        case projects
    }

    @State var searchText = ""
    @State var createContext: SessionCreateContext?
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

    var isSearching: Bool {
        !searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var hasArchivedControl: Bool {
        bridge.archivedCount > 0 || bridge.showsArchived
    }

    /// Pinned rows derived from Core's single row source; search never pins.
    var activeSessions: [SessionRow] {
        guard !isSearching else { return [] }
        return AppStateBridge.pinnedRows(bridge.sessionRows)
    }

    /// Recent rows minus the pinned section so every session renders once.
    var recentSessions: [SessionRow] {
        isSearching ? bridge.sessionRows : AppStateBridge.recentRows(bridge.sessionRows)
    }

    var eligibleCloudHosts: [CloudDirectoryHost] {
        guard let cloud else { return [] }
        let pairedIds = Set(bridge.hosts.map(\.hostId))
        return cloud.directory.hosts.filter { candidate in
            !pairedIds.contains(candidate.hostId) && candidate.access == .eligible(online: true)
        }
    }

    var body: some View {
        sessionListContent
            .navigationTitle(hostDisplayTitle)
            .largeNavigationTitle()
            .toolbarTitleMenu { hostSwitcherMenuContent }
            .toolbar { toolbar }
            .task(id: bridge.selectedHostId) { await prepare() }
            .sheet(item: $createContext) { context in
                SessionCreateView(
                    hostId: context.hostId,
                    initialAgentId: context.agentId,
                    initialCwd: context.cwd,
                    bridge: bridge,
                    openConversation: onSelect
                )
                .privacyShieldFromEnvironment()
            }
    }

    private var sessionListContent: some View {
        List(selection: $selectedId) {
            workbenchHeaderSection
            contentSections
            if hasArchivedControl {
                archivedToggle
            }
        }
        .listStyle(.insetGrouped)
        .listSectionSpacing(.compact)
        .contentMargins(.top, 4, for: .scrollContent)
        .overlay { stateOverlay }
        .searchable(text: $searchText, prompt: Text(L10nKey.sessionsSearch.key))
        .refreshable { await onRefresh() }
        .task(id: searchText) { await submitSearch() }
        .onAppear { clearProjectFilterIfNeeded() }
    }

    @ViewBuilder
    private var contentSections: some View {
        if bridge.displayState == .content {
            if isSearching || viewMode == .recent {
                if !activeSessions.isEmpty {
                    Section {
                        ForEach(activeSessions) { session in
                            sessionNavigationRow(session)
                        }
                    } header: {
                        listSectionHeader(L10n.sessionsPinnedActive)
                    }
                }
                if !recentSessions.isEmpty {
                    Section {
                        ForEach(recentSessions) { session in
                            sessionNavigationRow(session)
                        }
                    } header: {
                        if !isSearching, !activeSessions.isEmpty {
                            listSectionHeader(L10n.sessionsRecentTitle)
                        }
                    }
                }
                if bridge.hasMoreSessions {
                    paginationFooter
                }
            } else {
                projectSectionsContent
            }
        }
    }

    func sessionNavigationRow(_ session: SessionRow) -> some View {
        SessionNavigationRow(
            row: session,
            multiAgent: bridge.isMultiAgent,
            onSelect: onSelect,
            onDetails: onDetails,
            onFork: onFork
        )
    }

    private func submitSearch() async {
        let query = searchText
        guard query != bridge.sessionQuery else { return }
        try? await Task.sleep(for: .milliseconds(180))
        guard !Task.isCancelled else { return }
        try? await bridge.dispatch(.searchSessions(query: query))
        bridge.refresh(.sessionList)
    }

    private func prepare() async {
        guard let host else { return }
        async let support: Void = loadCreateSupportIfNeeded(hostId: host.hostId)
        async let refresh: Void = refreshSessionsIfNeeded(hostId: host.hostId)
        _ = await (support, refresh)
        if selectedId == nil, let active = currentSession {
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
    /// shown again. Core reloads page 1 for the unfiltered list.
    private func clearProjectFilterIfNeeded() {
        guard bridge.cwdFilter != nil, bridge.sessionHostId == host?.hostId else { return }
        Task { await bridge.setSessionWorkspaceFilter(nil) }
    }
}

struct SessionCreateContext: Identifiable {
    let hostId: String
    let agentId: String?
    let cwd: String?
    var id: String { "\(hostId)/\(agentId ?? "")/\(cwd ?? "")" }
}
