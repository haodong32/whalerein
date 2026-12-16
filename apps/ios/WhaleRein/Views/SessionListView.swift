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

    @State private var searchText = ""
    @State private var createContext: CreateContext?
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

    private var host: HostRow? {
        bridge.hosts.first { $0.hostId == bridge.selectedHostId } ?? bridge.hosts.first
    }

    private var hostConnectionStatus: HostConnectionStatus {
        guard let host else { return .offline }
        return bridge.hostStatus(for: host.hostId, fallbackOnline: host.online)
    }

    private var isHostOnline: Bool {
        hostConnectionStatus.isOnline
    }

    private var eligibleCloudHosts: [CloudDirectoryHost] {
        guard let cloud else { return [] }
        let pairedIds = Set(bridge.hosts.map(\.hostId))
        return cloud.directory.hosts.filter { candidate in
            !pairedIds.contains(candidate.hostId) && candidate.access == .eligible(online: true)
        }
    }

    private var sections: [AgentSessionSection] { bridge.agentSessionSections }
    private var isSearching: Bool {
        !searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }
    private var hasArchivedControl: Bool {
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

    private func sessionNavigationRow(_ session: SessionRow, showContext: Bool) -> some View {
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
                    if let host, isHostOnline, bridge.canCreateSession(hostId: host.hostId) {
                        Button(L10n.sessionsCreateTitle.key) {
                            let remembered = SessionCreateMemory.load(hostId: host.hostId)
                            createContext = CreateContext(
                                hostId: host.hostId,
                                agentId: remembered?.agentId,
                                cwd: remembered?.cwd ?? bridge.recentSessionFolders.compactMap(\.path).first
                            )
                        }
                        .buttonStyle(.borderedProminent)
                    }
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
                sessionNavigationRow(session, showContext: false)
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
            SessionCreateMemory.save(hostId: hostId, agentId: agentId, cwd: folder.path)
            onQuickCreate(agentId, folder.path ?? "", folder.name)
        } else {
            createContext = CreateContext(hostId: hostId, agentId: nil, cwd: folder.path)
        }
    }

    private var hostSubtitle: String? {
        switch hostConnectionStatus {
        case .connected, .degraded:
            return nil
        case .unknown, .connecting:
            return L10n.conversationConnectionConnecting.string
        case .reconnecting:
            return L10n.conversationConnectionReconnecting.string
        case .disconnected, .offline:
            return L10n.cloudHostOffline.string
        case .unavailable(let code):
            return L10nKey.hostConnectionErrorKey(for: code).string
        }
    }

    private var hostDisplayTitle: String {
        cleanHostName(host?.displayName ?? L10n.switcherTitle.string)
    }

    private func cleanHostName(_ raw: String) -> String {
        if raw.hasSuffix(".local"), raw.count > 6 {
            return String(raw.dropLast(6))
        }
        return raw
    }

    @ViewBuilder
    private var hostSwitcherMenuContent: some View {
        Section(L10n.hostsTitle.key) {
            ForEach(bridge.hosts) { candidate in
                let online = bridge.hostStatus(for: candidate.hostId, fallbackOnline: candidate.online).isOnline
                Button {
                    Task { await onSelectHost(candidate.hostId) }
                } label: {
                    let name = cleanHostName(candidate.displayName)
                    let label = online
                        ? name
                        : "\(name) (\(L10n.cloudHostOffline.string))"
                    if candidate.hostId == host?.hostId {
                        Label(label, systemImage: "checkmark")
                    } else {
                        Text(verbatim: label)
                    }
                }
            }
        }

        if !eligibleCloudHosts.isEmpty, let cloud {
            Section(L10n.cloudDirectoryAvailableToConnect.key) {
                ForEach(eligibleCloudHosts) { candidate in
                    Button {
                        Task { await cloud.connect(candidate) }
                    } label: {
                        Label(
                            candidate.displayName.isEmpty ? candidate.shortHostId : candidate.displayName,
                            systemImage: "plus.circle"
                        )
                    }
                }
            }
        }

        Section {
            Button(action: onAddHost) {
                Label(L10n.cloudPairSelfHosted.key, systemImage: "qrcode")
            }
        }
    }

    private var toolbar: some ToolbarContent {
        ToolbarItemGroup(placement: .topBarTrailing) {
            if bridge.hosts.count > 1 || !eligibleCloudHosts.isEmpty {
                Menu {
                    hostSwitcherMenuContent
                } label: {
                    Image(systemName: "desktopcomputer")
                }
                .accessibilityLabel(Text(L10n.hostsPicker.key))
                .accessibilityIdentifier("sessions.hostSwitcher")
            }

            if let host, bridge.canCreateSession(hostId: host.hostId) {
                Button {
                    let remembered = SessionCreateMemory.load(hostId: host.hostId)
                    createContext = CreateContext(
                        hostId: host.hostId,
                        agentId: remembered?.agentId,
                        cwd: remembered?.cwd ?? bridge.recentSessionFolders.compactMap(\.path).first
                    )
                } label: {
                    Image(systemName: "square.and.pencil")
                }
                .disabled(!isHostOnline)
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