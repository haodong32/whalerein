// Agent -> folder -> conversation list rendered from Core's session snapshot.

import SwiftUI
import WhaleReinMobile

struct SessionListView: View {
    let bridge: AppStateBridge
    @Binding var selectedId: String?
    let currentSession: SessionContext?
    let onRefresh: () async -> Void
    let onSelectHost: (String) async -> Void
    let onSelect: (SessionRow) -> Void
    let onDetails: (SessionRow) -> Void
    let onFork: (SessionRow) -> Void
    let onQuickCreate: (String, String, String) -> Void
    let onSettings: () -> Void

    @State private var searchText = ""
    @State private var createContext: CreateContext?
    @SceneStorage("sessions.collapsedFolders") private var collapsedFolders = ""

    private var host: HostRow? {
        bridge.hosts.first { $0.hostId == bridge.selectedHostId } ?? bridge.hosts.first
    }
    private var sections: [AgentSessionSection] { bridge.agentSessionSections }
    private var isSearching: Bool {
        !searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }
    private var hasArchivedControl: Bool {
        (bridge.sessionList?.archivedCount ?? 0) > 0 || bridge.sessionList?.showsArchived == true
    }

    var body: some View {
        List(selection: $selectedId) {
            if !bridge.sessionRows.isEmpty {
                ForEach(sections) { section in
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
        .navigationTitle(L10n.switcherTitle.key)
        .largeNavigationTitle()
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

    @ViewBuilder
    private var emptyOrLoadingOverlay: some View {
        if bridge.sessionRows.isEmpty {
            if bridge.sessionList?.status == .loading || bridge.sessionList == nil {
                ProgressView(L10n.sessionsLoading.key)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .accessibilityIdentifier("sessions.loading")
            } else if bridge.sessionList?.status == .failed {
                let code = bridge.sessionList?.error.map { AppStateBridge.appErrorCode($0.code) } ?? .internalError
                ContentUnavailableView {
                    Label(L10n.commonError.key, systemImage: "exclamationmark.triangle")
                } description: {
                    Text(L10nKey.errorKey(for: code).key)
                } actions: {
                    Button(L10n.commonRetry.key) { Task { await onRefresh() } }
                }
            } else if isSearching {
                ContentUnavailableView.search(text: searchText)
            } else if !hasArchivedControl {
                ContentUnavailableView {
                    Label(L10n.conversationNoSessionsTitle.key, systemImage: "bubble.left.and.bubble.right")
                } description: {
                    Text(L10n.sessionsEmpty.key)
                } actions: {
                    Button(L10n.commonRetry.key) { Task { await onRefresh() } }
                }
            }
        }
    }

    private func agentHeader(_ section: AgentSessionSection) -> some View {
        HStack(spacing: 7) {
            Circle()
                .fill(section.isOnline ? Color.green : Color(.tertiaryLabel))
                .frame(width: 7, height: 7)
                .accessibilityHidden(true)
            Text(verbatim: section.name)
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(section.isOnline ? Color(.label) : .secondary)
            Spacer()
            if !section.isOnline {
                Text(L10n.sessionsAgentOffline.key)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .textCase(nil)
        .accessibilityIdentifier("sessions.agent.\(section.id)")
    }

    private func folderGroup(_ folder: SessionFolderGroup, agentId: String?, isOnline: Bool) -> some View {
        DisclosureGroup(isExpanded: expansionBinding(folder)) {
            ForEach(bridge.rows(in: folder)) { session in
                NavigationLink(value: scopedId(session)) {
                    sessionRow(session)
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
        } label: {
            HStack(spacing: 8) {
                Image(systemName: "folder")
                    .foregroundStyle(Color.accentColor)
                Text(verbatim: folder.name)
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                Spacer(minLength: 4)
                Text(verbatim: "\(folder.sessions.count)")
                    .font(.callout.monospacedDigit())
                    .foregroundStyle(.secondary)
            }
            .accessibilityElement(children: .combine)
            .accessibilityIdentifier("sessions.folder.toggle.\(folder.id)")
        }
        .tint(.secondary)
        .swipeActions(edge: .leading, allowsFullSwipe: false) {
            if isOnline, let host, bridge.canCreateSession(hostId: host.hostId) {
                Button {
                    triggerCreate(hostId: host.hostId, agentId: agentId, folder: folder)
                } label: {
                    Label(L10n.sessionsCreateTitle.key, systemImage: "plus")
                }
                .tint(.accentColor)
            }
        }
        .contextMenu {
            if isOnline, let host, bridge.canCreateSession(hostId: host.hostId) {
                Button(L10n.sessionsCreateTitle.key) {
                    triggerCreate(hostId: host.hostId, agentId: agentId, folder: folder)
                }
            }
        }
    }

    private func triggerCreate(hostId: String, agentId: String?, folder: SessionFolderGroup) {
        if let agentId {
            onQuickCreate(agentId, folder.path ?? "", folder.name)
        } else {
            createContext = CreateContext(hostId: hostId, agentId: nil, cwd: folder.path)
        }
    }

    private var toolbar: some ToolbarContent {
        ToolbarItemGroup(placement: .topBarTrailing) {
            if bridge.hosts.count > 1 {
                Menu {
                    ForEach(bridge.hosts) { candidate in
                        Button {
                            Task { await onSelectHost(candidate.hostId) }
                        } label: {
                            if candidate.hostId == host?.hostId {
                                Label(candidate.displayName, systemImage: "checkmark")
                            } else {
                                Text(verbatim: candidate.displayName)
                            }
                        }
                    }
                } label: {
                    Image(systemName: "desktopcomputer")
                }
                .accessibilityLabel(Text(L10n.hostsPicker.key))
            }
            if let host, bridge.canCreateSession(hostId: host.hostId) {
                Button {
                    createContext = CreateContext(
                        hostId: host.hostId,
                        agentId: nil,
                        cwd: bridge.recentSessionFolders.compactMap(\.path).first
                    )
                } label: {
                    Image(systemName: "square.and.pencil")
                }
                .accessibilityLabel(Text(L10n.sessionsCreateTitle.key))
                .accessibilityIdentifier("sessions.create")
            }
            Button(action: onSettings) {
                Image(systemName: "gearshape")
            }
            .accessibilityLabel(Text(L10n.hostsSettings.key))
            .accessibilityIdentifier("sessions.settings")
        }
    }

    private func expansionBinding(_ folder: SessionFolderGroup) -> Binding<Bool> {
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

private struct CreateContext: Identifiable {
    let hostId: String
    let agentId: String?
    let cwd: String?
    var id: String { "\(hostId)/\(agentId ?? "")/\(cwd ?? "")" }
}