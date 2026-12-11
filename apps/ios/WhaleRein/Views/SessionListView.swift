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

    var body: some View {
        List(selection: $selectedId) {
            content
        }
        .listStyle(.insetGrouped)
        .searchable(text: $searchText, prompt: Text(L10n.sessionsSearch.key))
        .refreshable { await onRefresh() }
        .task(id: bridge.selectedHostId) { await loadMetadata() }
        .task(id: searchText) {
            try? await Task.sleep(for: .milliseconds(180))
            guard !Task.isCancelled else { return }
            try? await bridge.dispatch(.searchSessions(query: searchText))
            bridge.refresh(.sessionList)
        }
        .navigationTitle(L10n.switcherTitle.key)
        .inlineNavigationTitle()
        .toolbar { toolbar }
        .sheet(item: $createContext) { context in
            SessionCreateView(
                hostId: context.hostId,
                initialAgentId: context.agentId,
                initialCwd: context.cwd,
                bridge: bridge,
                openConversation: onSelect
            )
        }
    }

    @ViewBuilder
    private var content: some View {
        if bridge.sessionList?.status == .loading && bridge.sessionRows.isEmpty {
            Section {
                HStack(spacing: 10) {
                    ProgressView()
                    Text(L10n.sessionsLoading.key).foregroundStyle(.secondary)
                }
            }
        } else if isSearching && bridge.sessionRows.isEmpty {
            ContentUnavailableView.search(text: searchText)
        } else if bridge.sessionRows.isEmpty {
            ContentUnavailableView {
                Label(L10n.conversationNoSessionsTitle.key, systemImage: "bubble.left.and.bubble.right")
            } description: {
                Text(L10n.sessionsEmpty.key)
            } actions: {
                Button(L10n.commonRetry.key) { Task { await onRefresh() } }
            }
        } else {
            ForEach(sections) { section in
                Section {
                    ForEach(section.folders) { folder in
                        folderGroup(folder, agentId: section.id)
                    }
                } header: {
                    agentHeader(section)
                }
            }
            archivedEntry
        }
    }

    private func agentHeader(_ section: AgentSessionSection) -> some View {
        HStack(spacing: 8) {
            Circle()
                .fill(section.isOnline ? Color.green : Color.secondary)
                .frame(width: 7, height: 7)
                .accessibilityHidden(true)
            Text(verbatim: section.name)
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(section.isOnline ? .primary : .secondary)
            Spacer()
            Text((section.isOnline ? L10n.sessionsAgentOnline : L10n.sessionsAgentOffline).key)
                .font(.caption2.weight(.medium))
                .foregroundStyle(section.isOnline ? Color.green : Color.secondary)
                .padding(.horizontal, 7)
                .padding(.vertical, 2)
                .background(.quaternary, in: Capsule())
            if section.isOnline, let host, bridge.canCreateSession(hostId: host.hostId) {
                Button {
                    createContext = CreateContext(
                        hostId: host.hostId,
                        agentId: section.id,
                        cwd: section.folders.first?.id
                    )
                } label: {
                    Image(systemName: "plus")
                        .font(.caption.weight(.semibold))
                        .frame(width: 22, height: 22)
                }
                .buttonStyle(.borderless)
                .accessibilityLabel(Text(L10n.sessionsCreateTitle.key))
                .accessibilityIdentifier("sessions.agent.create.\(section.id)")
            }
        }
        .textCase(nil)
        .opacity(section.isOnline ? 1 : 0.7)
        .accessibilityIdentifier("sessions.agent.\(section.id)")
    }

    @ViewBuilder
    private func folderGroup(_ folder: SessionFolderGroup, agentId: String) -> some View {
        folderHeader(folder, agentId: agentId)
        if isExpanded(folder) {
            ForEach(bridge.rows(in: folder)) { session in
                sessionRow(session)
                    .tag(scopedId(session))
                    .contentShape(Rectangle())
                    .listRowInsets(EdgeInsets(top: 6, leading: 44, bottom: 6, trailing: 16))
                    .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                        Button {
                            onFork(session)
                        } label: {
                            Label(L10n.sessionsForkAction.key, systemImage: "arrow.triangle.branch")
                        }
                        .tint(.indigo)
                    }
                    .contextMenu {
                        Button(L10n.sessionsDetailsTitle.key) { onSelect(session) }
                        Button(L10n.sessionsForkAction.key) { onFork(session) }
                    }
            }
        }
    }

    private func folderHeader(_ folder: SessionFolderGroup, agentId: String) -> some View {
        HStack(spacing: 8) {
            Button {
                toggle(folder)
            } label: {
                HStack(spacing: 7) {
                    Image(systemName: "folder")
                        .foregroundStyle(.tint)
                    Text(verbatim: folder.name)
                        .lineLimit(1)
                        .foregroundStyle(.primary)
                    Spacer(minLength: 4)
                    Text(verbatim: "\(folder.sessions.count)")
                        .font(.callout.monospacedDigit())
                        .foregroundStyle(.secondary)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .frame(maxWidth: .infinity, alignment: .leading)
            .accessibilityLabel(Text(verbatim: "\(folder.name), \(folder.sessions.count)"))
            .accessibilityIdentifier("sessions.folder.toggle.\(folder.id)")

            Button {
                toggle(folder)
            } label: {
                Image(systemName: isExpanded(folder) ? "chevron.down" : "chevron.right")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                    .frame(width: 24, height: 24)
            }
            .buttonStyle(.borderless)
            .accessibilityLabel(Text(
                isExpanded(folder)
                    ? L10n.sessionsCollapseFolder.key
                    : L10n.sessionsExpandFolder.key
            ))
        }
        .swipeActions(edge: .leading, allowsFullSwipe: false) {
            if let host, bridge.canCreateSession(hostId: host.hostId) {
                Button {
                    onQuickCreate(agentId, folder.path ?? "", folder.name)
                } label: {
                    Label(L10n.sessionsCreateTitle.key, systemImage: "plus")
                }
                .tint(.accentColor)
            }
        }
        .contextMenu {
            if let host, bridge.canCreateSession(hostId: host.hostId) {
                Button(L10n.sessionsCreateTitle.key) {
                    onQuickCreate(agentId, folder.path ?? "", folder.name)
                }
            }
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
                    createContext = CreateContext(hostId: host.hostId, agentId: nil, cwd: bridge.recentSessionFolders.first?.id)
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

    private func isExpanded(_ folder: SessionFolderGroup) -> Bool {
        isSearching || !collapsedFolderIds.contains(folder.id)
    }

    private func toggle(_ folder: SessionFolderGroup) {
        var ids = collapsedFolderIds
        if ids.contains(folder.id) {
            ids.remove(folder.id)
        } else {
            ids.insert(folder.id)
        }
        collapsedFolders = ids.sorted().joined(separator: "\n")
    }

    private var collapsedFolderIds: Set<String> {
        Set(collapsedFolders.split(separator: "\n").map(String.init))
    }

    private func scopedId(_ row: SessionRow) -> String? {
        "\(row.hostId)/\(row.sessionId)"
    }

    private func loadMetadata() async {
        guard let host else { return }
        await bridge.loadSessionAgents(hostId: host.hostId)
        await bridge.loadCreateSupport(hostId: host.hostId)
        if bridge.sessionList?.status == .idle || bridge.sessionList == nil {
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