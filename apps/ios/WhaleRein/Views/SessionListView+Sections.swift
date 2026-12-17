// Host status strip, Multi-Agent chips, mode picker, project sections, and
// empty/loading/failure overlays for SessionListView.

import SwiftUI
import WhaleReinMobile

extension SessionListView {
    // MARK: - Host status

    var hostPresentation: ConnectionPresentation {
        guard let host else { return .connecting }
        return bridge.sessionConnectionPresentation(hostId: host.hostId)
    }

    var hostIsOnline: Bool {
        guard let host else { return false }
        return bridge.hostStatus(for: host.hostId, fallbackOnline: host.online).isOnline
    }

    /// Host status row: every list state renders it, empty or not.
    var hostStatusStrip: some View {
        HStack(spacing: 8) {
            ConnectionStatusIndicator(presentation: hostPresentation, style: .full)
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 4)
        .padding(.vertical, 2)
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityIdentifier("sessions.hostStatus")
    }

    /// Single compact header section inside the List so the Host status, optional
    /// Agent chips, and mode picker stay tight under the large navigation title
    /// without stacking empty inset-grouped section gaps.
    var workbenchHeaderSection: some View {
        Section {
            VStack(alignment: .leading, spacing: 10) {
                hostStatusStrip
                if bridge.isMultiAgent, bridge.displayState == .content, !isSearching {
                    agentChipsBar
                }
                if !isSearching, bridge.displayState == .content {
                    modePicker
                }
            }
            .listRowInsets(EdgeInsets(top: 0, leading: 0, bottom: 0, trailing: 0))
            .listRowBackground(Color.clear)
            .listRowSeparator(.hidden)
        }
    }

    // MARK: - Mode & Agent filters

    private var modePicker: some View {
        Picker("", selection: viewModeBinding) {
            Text(L10n.sessionsModeRecent.key).tag(ViewMode.recent)
            Text(L10n.sessionsModeProjects.key).tag(ViewMode.projects)
        }
        .pickerStyle(.segmented)
        .labelsHidden()
        .accessibilityIdentifier("sessions.modePicker")
    }

    private var agentChipsBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(bridge.sessionAgentChips) { chip in
                    agentChip(chip)
                }
            }
            .padding(.vertical, 2)
        }
        .accessibilityIdentifier("sessions.agentChips")
    }

    private func agentChip(_ chip: SessionAgentChip) -> some View {
        Button {
            Task { await bridge.setSessionAgentFilter(chip.isAll ? nil : chip.id) }
        } label: {
            HStack(spacing: 6) {
                Circle()
                    .fill(chip.isOnline ? Color.green : Color(.tertiaryLabel))
                    .frame(width: 7, height: 7)
                    .accessibilityHidden(true)
                Text(verbatim: chip.title)
                    .font(.subheadline.weight(chip.isSelected ? .semibold : .regular))
                    .lineLimit(1)
                if chip.needsAttention {
                    Circle()
                        .fill(Color.orange)
                        .frame(width: 6, height: 6)
                        .accessibilityLabel(Text(L10nKey.sessionsNeedsConfirmation.key))
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 7)
            .foregroundStyle(chip.isSelected ? Color.white : Color.primary)
            .background(
                chip.isSelected ? Color.accentColor : Color(.secondarySystemFill),
                in: Capsule()
            )
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(chip.isSelected ? .isSelected : [])
        .accessibilityIdentifier("sessions.agentChip.\(chip.id)")
    }

    // MARK: - Projects

    var projectSectionsContent: some View {
        ProjectSectionsView(
            sections: AppStateBridge.projectSections(
                workspaces: bridge.sessionWorkspaces,
                agents: bridge.sessionAgents,
                isMultiAgent: bridge.isMultiAgent,
                agentFilter: bridge.agentFilter
            ),
            bridge: bridge,
            selectedId: $selectedId,
            hostId: bridge.sessionHostId,
            onSelect: onSelect,
            onDetails: onDetails,
            onFork: onFork,
            onCreate: { project in
                createContext = SessionCreateContext(
                    hostId: bridge.sessionHostId,
                    agentId: project.instanceId,
                    cwd: project.cwd
                )
            }
        )
    }

    func agentSectionHeader(_ agent: SessionListAgentSummary) -> some View {
        HStack(spacing: 7) {
            Circle()
                .fill(agent.isOnline ? Color.green : Color(.tertiaryLabel))
                .frame(width: 7, height: 7)
                .accessibilityHidden(true)
            Text(verbatim: agent.name)
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(agent.isOnline ? Color(.label) : .secondary)
            Spacer()
            if !agent.isOnline {
                Text(L10nKey.sessionsAgentOffline.key)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .textCase(nil)
        .accessibilityIdentifier("sessions.agent.\(agent.agentId)")
    }

    // MARK: - Shared list chrome

    func listSectionHeader(_ key: L10nKey) -> some View {
        Text(key.key)
            .font(.footnote.weight(.semibold))
            .foregroundStyle(.secondary)
            .textCase(nil)
    }

    var paginationFooter: some View {
        HStack {
            Spacer()
            if bridge.isLoadingMoreSessions {
                ProgressView()
                    .controlSize(.small)
            } else {
                Color.clear
                    .frame(width: 1, height: 1)
            }
            Spacer()
        }
        .listRowBackground(Color.clear)
        .accessibilityIdentifier("sessions.loadMore")
        .onAppear {
            Task { await bridge.loadMoreSessions() }
        }
    }

    var archivedToggle: some View {
        Section {
            Button {
                bridge.setShowsArchived(!bridge.showsArchived)
            } label: {
                HStack(spacing: 8) {
                    Image(systemName: "archivebox")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                    Text(bridge.showsArchived ? L10nKey.sessionsHideArchived.key : L10nKey.sessionsShowArchived.key)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                    Spacer()
                    Text(verbatim: "\(bridge.archivedCount)")
                        .font(.subheadline.monospacedDigit())
                        .foregroundStyle(.tertiary)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("sessions.archivedToggle")
        }
    }

    // MARK: - Display state

    @ViewBuilder
    var stateOverlay: some View {
        switch bridge.displayState {
        case .loading:
            ProgressView(L10nKey.sessionsLoading.key)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .accessibilityIdentifier("sessions.loading")
        case .failed:
            failureState
        case .empty:
            emptyState
        case .content:
            if isSearching, bridge.sessionRows.isEmpty {
                ContentUnavailableView.search(text: searchText)
            }
        }
    }

    private var failureState: some View {
        let code = bridge.sessionList?.error
            .map { AppStateBridge.appErrorCode($0.code) } ?? .internalError
        return ContentUnavailableView {
            Label(L10nKey.commonError.key, systemImage: "exclamationmark.triangle")
        } description: {
            Text(L10nKey.errorKey(for: code).key)
        } actions: {
            Button(L10nKey.commonRetry.key) { Task { await onRefresh() } }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("sessions.failed")
    }

    private var emptyState: some View {
        ContentUnavailableView {
            Label(L10nKey.conversationNoSessionsTitle.key, systemImage: "bubble.left.and.bubble.right")
        } description: {
            Text(L10nKey.sessionsEmpty.key)
        } actions: {
            if let host, hostIsOnline, bridge.canCreateSession(hostId: host.hostId) {
                Button(L10nKey.sessionsCreateTitle.key) {
                    openCreateSheet(for: host)
                }
                .buttonStyle(.borderedProminent)
            }
            Button(L10nKey.commonRetry.key) { Task { await onRefresh() } }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("sessions.empty")
    }

    func openCreateSheet(for host: HostRow) {
        let remembered = SessionCreateMemory.load(hostId: host.hostId)
        createContext = SessionCreateContext(
            hostId: host.hostId,
            agentId: bridge.agentFilter ?? remembered?.agentId,
            cwd: remembered?.cwd
        )
    }
}

/// Projects-mode rows, grouped by Agent only when Core reports a Multi-Agent
/// Host with no active Agent filter.
struct ProjectSectionsView: View {
    let sections: [SessionProjectSection]
    let bridge: AppStateBridge
    @Binding var selectedId: String?
    let hostId: String
    let onSelect: (SessionRow) -> Void
    let onDetails: (SessionRow) -> Void
    let onFork: (SessionRow) -> Void
    let onCreate: (WorkspaceSummaryView) -> Void

    @ViewBuilder
    var body: some View {
        if sections.allSatisfy(\.projects.isEmpty) {
            Section {
                ContentUnavailableView {
                    Label(L10nKey.sessionsProjectEmpty.key, systemImage: "folder")
                }
                .listRowBackground(Color.clear)
            }
        } else {
            ForEach(sections) { section in
                Section {
                    ForEach(section.projects, id: \.cwd) { project in
                        projectLink(project, agentName: section.agent?.name)
                    }
                } header: {
                    if let agent = section.agent {
                        HStack(spacing: 7) {
                            Circle()
                                .fill(agent.isOnline ? Color.green : Color(.tertiaryLabel))
                                .frame(width: 7, height: 7)
                                .accessibilityHidden(true)
                            Text(verbatim: agent.name)
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(agent.isOnline ? Color(.label) : .secondary)
                            Spacer()
                            if !agent.isOnline {
                                Text(L10nKey.sessionsAgentOffline.key)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                        .textCase(nil)
                        .accessibilityIdentifier("sessions.agent.\(agent.agentId)")
                    }
                }
            }
        }
    }

    private func projectLink(_ project: WorkspaceSummaryView, agentName: String?) -> some View {
        NavigationLink {
            ProjectSessionsView(
                hostId: hostId,
                project: project,
                agentName: agentName,
                bridge: bridge,
                selectedId: $selectedId,
                onSelect: onSelect,
                onDetails: onDetails,
                onFork: onFork,
                onCreate: { onCreate(project) }
            )
        } label: {
            SessionProjectRow(project: project)
        }
        .accessibilityIdentifier("sessions.project.link.\(project.cwd)")
    }
}
