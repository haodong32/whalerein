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
                        folderGroup(folder, in: section)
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
        }
        .textCase(nil)
        .opacity(section.isOnline ? 1 : 0.7)
        .accessibilityIdentifier("sessions.agent.\(section.id)")
    }

    private func folderGroup(
        _ folder: SessionFolderGroup,
        in section: AgentSessionSection
    ) -> some View {
        DisclosureGroup(isExpanded: expansionBinding(folder)) {
            ForEach(bridge.rows(in: folder)) { session in
                sessionRow(session)
                    .tag(scopedId(session))
                    .contentShape(Rectangle())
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
        } label: {
            folderLabel(folder, section: section)
        }
        .tint(.secondary)
    }

    private func folderLabel(_ folder: SessionFolderGroup, section: AgentSessionSection) -> some View {
        HStack(spacing: 6) {
            Label {
                Text(verbatim: folder.name)
                    .lineLimit(1)
            } icon: {
                Image(systemName: "folder")
            }
            .badge(folder.sessions.count)
            Spacer(minLength: 4)
            if section.isOnline, let host, bridge.canCreateSession(hostId: host.hostId) {
                Button {
                    onQuickCreate(section.id, folder.id, folder.name)
                } label: {
                    Image(systemName: "plus")
                        .font(.caption.weight(.semibold))
                        .frame(width: 24, height: 24)
                }
                .buttonStyle(.borderless)
                .accessibilityLabel(Text(L10n.sessionsCreateTitle.key))
                .accessibilityIdentifier("sessions.folder.create.\(folder.id)")
                .contextMenu {
                    Button(L10n.sessionsCreateTitle.key) {
                        onQuickCreate(section.id, folder.id, folder.name)
                    }
                }
            }
        }
    }

    private func sessionRow(_ session: SessionRow) -> some View {
        HStack(spacing: 8) {
            VStack(alignment: .leading, spacing: 2) {
                Text(verbatim: session.title)
                    .font(.body)
                    .lineLimit(1)
                Text(dateText(session.updatedAtUnixMs))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            Spacer(minLength: 6)
            if session.running {
                Circle()
                    .fill(Color.accentColor)
                    .frame(width: 7, height: 7)
                    .accessibilityLabel(Text(L10n.sessionsRunning.key))
            } else if session.queuedPrompts > 0 {
                Circle()
                    .fill(Color.orange)
                    .frame(width: 7, height: 7)
                    .accessibilityLabel(Text(L10n.sessionsQueued.key))
            }
        }
        .accessibilityIdentifier("session.row.\(session.sessionId)")
    }

    private var archivedEntry: some View {
        Section {
            Button {
                bridge.setShowsArchived(!(bridge.sessionList?.showsArchived ?? false))
            } label: {
                let title = bridge.sessionList?.showsArchived == true
                    ? L10n.sessionsHideArchived.string
                    : L10n.sessionsShowArchived.string
                Label {
                    Text(verbatim: "\(title) (\(bridge.sessionList?.archivedCount ?? 0))")
                } icon: {
                    Image(systemName: "archivebox")
                }
            }
            .accessibilityIdentifier("sessions.archivedToggle")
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

    private func expansionBinding(_ folder: SessionFolderGroup) -> Binding<Bool> {
        Binding(
            get: { isSearching || !collapsedFolders.contains(folder.id) },
            set: { expanded in
                var ids = Set(collapsedFolders.split(separator: "\n").map(String.init))
                if expanded { ids.remove(folder.id) } else { ids.insert(folder.id) }
                collapsedFolders = ids.sorted().joined(separator: "\n")
            }
        )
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

    private func dateText(_ milliseconds: Int64) -> String {
        let date = Date(timeIntervalSince1970: TimeInterval(milliseconds) / 1000)
        if Date().timeIntervalSince(date) > 7 * 24 * 60 * 60 {
            return date.formatted(.dateTime.month(.abbreviated).day())
        }
        return date.formatted(.relative(presentation: .named))
    }
}

private struct CreateContext: Identifiable {
    let hostId: String
    let agentId: String?
    let cwd: String?
    var id: String { "\(hostId)/\(agentId ?? "")/\(cwd ?? "")" }
}