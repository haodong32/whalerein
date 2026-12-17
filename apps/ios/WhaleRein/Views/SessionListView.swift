// Main Workbench: top host switcher, pinned active sessions (NeedsConfirmation /
// Running), and a segmented Recent / Projects switch (Plan A).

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
    let onQuickCreate: (String, String, String) -> Void
    let onAddHost: () -> Void
    let onSettings: () -> Void

    private enum ViewMode: String {
        case recent
        case projects
    }

    @State var searchText = ""
    @State var createContext: SessionCreateContext?
    @SceneStorage("sessions.viewMode") private var viewModeRaw = ViewMode.recent.rawValue
    @SceneStorage("sessions.collapsedFolders") private var collapsedFolders = ""

    private var viewMode: ViewMode {
        ViewMode(rawValue: viewModeRaw) ?? .recent
    }

    private var viewModeBinding: Binding<ViewMode> {
        Binding(
            get: { viewMode },
            set: { viewModeRaw = $0.rawValue }
        )
    }

    var host: HostRow? {
        bridge.hosts.first { $0.hostId == bridge.selectedHostId } ?? bridge.hosts.first
    }

    var hostConnectionStatus: HostConnectionStatus {
        guard let host else { return .offline }
        return bridge.hostStatus(for: host.hostId, fallbackOnline: host.online)
    }

    var isHostOnline: Bool {
        hostConnectionStatus.isOnline
    }

    var eligibleCloudHosts: [CloudDirectoryHost] {
        guard let cloud else { return [] }
        let pairedIds = Set(bridge.hosts.map(\.hostId))
        return cloud.directory.hosts.filter { candidate in
            !pairedIds.contains(candidate.hostId) && candidate.access == .eligible(online: true)
        }
    }

    private var sections: [AgentSessionSection] { bridge.agentSessionSections }
    private var groupedSections: [AgentSessionSection] {
        SessionListSections.grouped(
            sections,
            pinnedSessionIds: Set(activeSessions.map(\.sessionId))
        )
    }
    var isSearching: Bool {
        !searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }
    var hasArchivedControl: Bool {
        (bridge.sessionList?.archivedCount ?? 0) > 0 || bridge.sessionList?.showsArchived == true
    }

    private var activeSessions: [SessionRow] {
        guard !isSearching else { return [] }
        return bridge.sessionRows
            .filter { $0.status == .needsConfirmation || $0.status == .running }
            .sorted { lhs, rhs in
                if lhs.status != rhs.status {
                    return lhs.status == .needsConfirmation
                }
                return lhs.updatedAtUnixMs > rhs.updatedAtUnixMs
            }
    }

    private var recentSessions: [SessionRow] {
        let activeIds = Set(activeSessions.map(\.sessionId))
        return bridge.sessionRows
            .filter { isSearching || !activeIds.contains($0.sessionId) }
            .sorted { $0.updatedAtUnixMs > $1.updatedAtUnixMs }
    }

    var body: some View {
        List(selection: $selectedId) {
            if !isSearching && !bridge.sessionRows.isEmpty {
                Section {
                    Picker("", selection: viewModeBinding) {
                        Text(L10n.sessionsModeRecent.key).tag(ViewMode.recent)
                        Text(L10n.sessionsModeProjects.key).tag(ViewMode.projects)
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .accessibilityIdentifier("sessions.modePicker")
                }
                .listRowBackground(Color.clear)
                .listRowInsets(EdgeInsets(top: 0, leading: 0, bottom: 0, trailing: 0))
            }

            if let host, !isHostOnline, !bridge.sessionRows.isEmpty {
                Section {
                    Label {
                        Text(String(format: L10n.sessionsHostOfflineCached.string, host.displayName))
                    } icon: {
                        Image(systemName: "wifi.slash")
                    }
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("sessions.offlineBanner")
                }
            }

            if !activeSessions.isEmpty {
                Section {
                    ForEach(activeSessions) { session in
                        sessionNavigationRow(session, showContext: true)
                    }
                } header: {
                    Text(L10n.sessionsPinnedActive.key)
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(.secondary)
                        .textCase(nil)
                }
            }

            if isSearching || viewMode == .recent {
                if !recentSessions.isEmpty {
                    Section {
                        ForEach(recentSessions) { session in
                            sessionNavigationRow(session, showContext: true)
                        }
                    } header: {
                        if !isSearching && !activeSessions.isEmpty {
                            Text(L10n.sessionsRecentTitle.key)
                                .font(.footnote.weight(.semibold))
                                .foregroundStyle(.secondary)
                                .textCase(nil)
                        }
                    }
                }
            } else if !bridge.sessionRows.isEmpty {
                ForEach(groupedSections) { section in
                    Section {
                        ForEach(section.folders) { folder in
                            folderGroup(folder, agentId: section.agentId, isOnline: section.isOnline)
                        }
                    } header: {
                        agentHeader(section)
                    }
                }
            }

            if hasArchivedControl {
                archivedEntry
            }
        }
        .listStyle(.insetGrouped)
        .listSectionSpacing(.compact)
        .overlay { emptyOrLoadingOverlay }
        .searchable(text: $searchText, prompt: Text(L10n.sessionsSearch.key))
        .refreshable { await onRefresh() }
        .onAppear {
            if bridge.sessionList?.status == .ready {
                Task { await onRefresh() }
            }
        }
        .task(id: bridge.selectedHostId) { await loadMetadata() }
        .task(id: searchText) {
            guard searchText != (bridge.sessionList?.query ?? "") else { return }
            try? await Task.sleep(for: .milliseconds(180))
            guard !Task.isCancelled else { return }
            try? await bridge.dispatch(.searchSessions(query: searchText))
            bridge.refresh(.sessionList)
        }
        .navigationTitle(hostDisplayTitle)
        .largeNavigationTitle()
        .navigationSubtitleIfPresent(hostSubtitle)
        .toolbarTitleMenu { hostSwitcherMenuContent }
        .toolbar { toolbar }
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

    func sessionNavigationRow(_ session: SessionRow, showContext: Bool) -> some View {
        NavigationLink(value: scopedId(session)) {
            sessionRow(session, showContext: showContext)
        }
        .tag(scopedId(session))
        .simultaneousGesture(TapGesture().onEnded {
            onSelect(session)
        })
        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
            if session.canFork {
                Button {
                    onFork(session)
                } label: {
                    Label(L10n.sessionsForkAction.key, systemImage: "arrow.triangle.branch")
                }
                .tint(.indigo)
            }
        }
        .contextMenu {
            Button(L10n.sessionsDetailsTitle.key) { onDetails(session) }
            if session.canFork {
                Button(L10n.sessionsForkAction.key) { onFork(session) }
            }
        }
    }

    func expansionBinding(_ folder: SessionFolderGroup) -> Binding<Bool> {
        Binding(
            get: { isSearching || !collapsedFolderIds.contains(folder.id) },
            set: { expanded in
                var ids = collapsedFolderIds
                if expanded {
                    ids.remove(folder.id)
                } else {
                    ids.insert(folder.id)
                }
                collapsedFolders = ids.sorted().joined(separator: "\n")
            }
        )
    }

    private var collapsedFolderIds: Set<String> {
        Set(collapsedFolders.split(separator: "\n").map(String.init))
    }

    private func scopedId(_ row: SessionRow) -> String {
        "\(row.hostId)/\(row.sessionId)"
    }

    private func loadMetadata() async {
        guard let host else { return }
        if !bridge.createSupportKnown(hostId: host.hostId) || bridge.agents(for: host.hostId).isEmpty {
            await bridge.loadCreateSupport(hostId: host.hostId)
        }
        let status = bridge.sessionList?.status
        if status == nil || status == .idle {
            await onRefresh()
        }
        if selectedId == nil, let active = currentSession {
            selectedId = "\(active.hostId)/\(active.sessionId)"
        }
    }
}

struct SessionCreateContext: Identifiable {
    let hostId: String
    let agentId: String?
    let cwd: String?
    var id: String { "\(hostId)/\(agentId ?? "")/\(cwd ?? "")" }
}
