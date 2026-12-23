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

    /// Host status row rendered whenever a Host is selected.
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
    @ViewBuilder
    var workbenchHeaderSection: some View {
        if host != nil {
            Section {
                VStack(alignment: .leading, spacing: 10) {
                    hostStatusStrip
                    if bridge.isMultiAgent, effectiveDisplayState == .content, !isSearching {
                        agentChipsBar
                    }
                    if !isSearching, effectiveDisplayState == .content {
                        modePicker
                    }
                }
                .listRowInsets(EdgeInsets(top: 2, leading: 0, bottom: 6, trailing: 0))
                .listRowBackground(Color.clear)
                .listRowSeparator(.hidden)
            }
        }
    }

    /// Cloud-only feedback for a host switch started from the switcher menu.
    /// The paired root has no directory-level error banner, so a failed
    /// connect would otherwise be silent; a quota error still reaches the
    /// device sheet through the same model state the directory uses. The
    /// error/quota decision itself is unit-tested on
    /// `CloudHostSwitcherPresentation`; this is the thin renderer.
    @ViewBuilder
    var cloudFeedbackSection: some View {
        if let cloud, let feedback = cloudSwitcher.feedback {
            Section {
                VStack(alignment: .leading, spacing: 10) {
                    Label(feedback.errorKey.key, systemImage: "exclamationmark.triangle.fill")
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .accessibilityIdentifier("sessions.cloudError")
                    if feedback.offersManageDevices {
                        Button(L10n.cloudManageDevices.key) {
                            cloud.openDevicesSheet()
                        }
                        .font(.footnote.weight(.medium))
                        .accessibilityIdentifier("sessions.cloudError.manageDevices")
                    }
                }
            }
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
                if !chip.isAll, !chip.isOnline {
                    Circle()
                        .fill(chip.isSelected ? Color.white.opacity(0.65) : Color(.tertiaryLabel))
                        .frame(width: 6, height: 6)
                        .accessibilityHidden(true)
                }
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
            .foregroundStyle(
                chip.isSelected
                    ? Color.white
                    : (chip.isAll || chip.isOnline ? Color.primary : Color.secondary)
            )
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
            activeProjectScopeCwd: $activeProjectScopeCwd,
            hostId: bridge.sessionHostId,
            canCreateEmpty: bridge.canCreateSession(hostId: bridge.sessionHostId)
                && bridge.hostStatus(
                    for: bridge.sessionHostId,
                    fallbackOnline: bridge.host(bridge.sessionHostId)?.online ?? false
                ).isOnline,
            onSelect: onSelect,
            onDetails: onDetails,
            onFork: onFork,
            onCreate: { project in
                createContext = SessionCreateContext(
                    hostId: bridge.sessionHostId,
                    agentId: project.instanceId,
                    cwd: project.cwd
                )
            },
            onCreateEmpty: {
                createContext = SessionCreateContext(
                    hostId: bridge.sessionHostId,
                    agentId: nil,
                    cwd: nil
                )
            }
        )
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
                HStack(spacing: 6) {
                    Image(systemName: "archivebox")
                        .font(.footnote)
                    Text(bridge.showsArchived ? L10nKey.sessionsHideArchived.key : L10nKey.sessionsShowArchived.key)
                        .font(.footnote)
                    Text(verbatim: "(\(bridge.archivedCount))")
                        .font(.footnote.monospacedDigit())
                        .foregroundStyle(.secondary)
                    Spacer(minLength: 0)
                    Image(systemName: bridge.showsArchived ? "chevron.up" : "chevron.down")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.tertiary)
                }
                .foregroundStyle(.secondary)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .listRowBackground(Color.clear)
            .listRowInsets(EdgeInsets(top: 4, leading: 4, bottom: 4, trailing: 4))
            .accessibilityIdentifier("sessions.archivedToggle")
        }
    }

    // MARK: - Display state

    @ViewBuilder
    var stateOverlay: some View {
        switch hostsPresentation {
        case .loading:
            hostsLoadingState
        case .failed:
            hostsFailureState
        case .noHosts:
            noHostsState
        case .content:
            switch sessionOverlay {
            case .content:
                EmptyView()
            case .loading:
                ProgressView(L10nKey.sessionsLoading.key)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .accessibilityIdentifier("sessions.loading")
            case .failed:
                failureState
            case .empty:
                emptyState
            case .filteredEmpty:
                filteredEmptyState
            case .searchEmpty:
                ContentUnavailableView.search(text: searchText)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .accessibilityIdentifier("sessions.searchEmpty")
            case .archivedOnly:
                archivedOnlyState
            }
        }
    }

    private var filteredEmptyState: some View {
        ContentUnavailableView {
            Label(L10nKey.sessionsFilteredEmpty.key, systemImage: "line.3.horizontal.decrease.circle")
        } actions: {
            Button(L10nKey.sessionsClearFilters.key) {
                Task {
                    await bridge.setSessionAgentFilter(nil)
                    await bridge.setSessionWorkspaceFilter(nil)
                }
            }
            .buttonStyle(.borderedProminent)
            .accessibilityIdentifier("sessions.clearFilters")
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("sessions.filteredEmpty")
    }

    private var noHostsState: some View {
        ContentUnavailableView {
            Label(L10nKey.conversationNoHostsTitle.key, systemImage: "desktopcomputer")
        } description: {
            Text(
                isStandaloneShell
                    ? L10n.hostsEmpty.key
                    : L10n.hostsEmptyCloud.key
            )
        } actions: {
            if isStandaloneShell, let onAddHost {
                Button(L10n.hostsAdd.key) {
                    onAddHost()
                }
                .buttonStyle(.borderedProminent)
                .accessibilityIdentifier("sessions.addHost")
                Button(L10n.commonRetry.key) { Task { await onRefresh() } }
                    .buttonStyle(.bordered)
                    .accessibilityIdentifier("sessions.noHostsRetry")
            } else {
                Button(L10n.commonRetry.key) { Task { await onRefresh() } }
                    .buttonStyle(.borderedProminent)
                    .accessibilityIdentifier("sessions.noHostsRetry")
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("sessions.noHosts")
    }

    private var hostsLoadingState: some View {
        ProgressView(L10nKey.sessionsLoading.key)
            .foregroundStyle(.secondary)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .accessibilityIdentifier("sessions.hostsLoading")
    }

    /// A failed Host load is not an authoritative empty account. Surface the
    /// failure with retry instead of claiming there are no Hosts.
    private var hostsFailureState: some View {
        let code = bridge.hostsLoadError ?? .internalError
        return ContentUnavailableView {
            Label(L10nKey.hostsLoadError.key, systemImage: "exclamationmark.triangle")
        } description: {
            Text(L10nKey.errorKey(for: code).key)
        } actions: {
            Button(L10n.commonRetry.key) { Task { await onRefresh() } }
                .buttonStyle(.borderedProminent)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("sessions.hostsFailed")
    }

    /// Every matching session is archived and archived rows are hidden. The
    /// archive toggle reveals them without clearing the active filter.
    private var archivedOnlyState: some View {
        ContentUnavailableView {
            Label(L10nKey.sessionsArchivedOnly.key, systemImage: "archivebox")
        } actions: {
            Button(L10nKey.sessionsShowArchived.key) {
                bridge.setShowsArchived(true)
            }
            .buttonStyle(.borderedProminent)
            .accessibilityIdentifier("sessions.archivedOnly.showArchived")
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("sessions.archivedOnly")
    }

    private var isStandaloneShell: Bool {
        bridge.shell?.service == InstanceServiceKind.standalone.rawValue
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
                .buttonStyle(.borderedProminent)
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
                Button(L10nKey.commonRetry.key) { Task { await onRefresh() } }
                    .buttonStyle(.bordered)
            } else {
                Button(L10nKey.commonRetry.key) { Task { await onRefresh() } }
                    .buttonStyle(.borderedProminent)
            }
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
    /// Workspace scope the pushed drill-down owns; the root uses it to tell a
    /// live project scope from a late dispatch after the drill-down popped.
    @Binding var activeProjectScopeCwd: String?
    let hostId: String
    /// The empty-computer action mirrors the toolbar: available only when the
    /// Host can create sessions and is online.
    let canCreateEmpty: Bool
    let onSelect: (SessionRow) -> Void
    let onDetails: (SessionRow) -> Void
    let onFork: (SessionRow) -> Void
    let onCreate: (WorkspaceSummaryView) -> Void
    let onCreateEmpty: () -> Void

    @ViewBuilder
    var body: some View {
        if sections.allSatisfy(\.projects.isEmpty) {
            switch Self.emptyPresentation(
                filterActive: bridge.agentFilter != nil || bridge.cwdFilter != nil,
                sessionsExist: !bridge.sessionRows.isEmpty
            ) {
            case .filteredEmpty:
                Section {
                    filteredEmptyState
                        .listRowBackground(Color.clear)
                }
            case .sessionsWithoutProjects:
                Section {
                    emptyComputerState(hasSessions: true)
                        .listRowBackground(Color.clear)
                }
            case .noSessions:
                Section {
                    emptyComputerState(hasSessions: false)
                        .listRowBackground(Color.clear)
                }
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
                            if !agent.isOnline {
                                Circle()
                                    .fill(Color(.tertiaryLabel))
                                    .frame(width: 6, height: 6)
                                    .accessibilityHidden(true)
                            }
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

    private func emptyComputerState(hasSessions: Bool) -> some View {
        // `hasSessions` comes from the shared empty-presentation decision:
        // Core skips sessions without a working directory when it groups
        // workspaces, so "no projects" can coexist with sessions on the Host.
        return ContentUnavailableView {
            Label(
                hasSessions
                    ? L10nKey.sessionsEmptyNoProjects.key
                    : L10nKey.sessionsEmptyComputer.key,
                systemImage: hasSessions ? "folder" : "bubble.left.and.bubble.right"
            )
        } actions: {
            if canCreateEmpty {
                Button(L10nKey.sessionsCreateTitle.key) {
                    onCreateEmpty()
                }
                .buttonStyle(.borderedProminent)
                .accessibilityIdentifier("sessions.emptyComputer.create")
            }
        }
        .accessibilityIdentifier("sessions.emptyComputer")
    }

    private var filteredEmptyState: some View {
        ContentUnavailableView {
            Label(L10nKey.sessionsFilteredEmpty.key, systemImage: "line.3.horizontal.decrease.circle")
        } actions: {
            Button(L10nKey.sessionsClearFilters.key) {
                Task {
                    await bridge.setSessionAgentFilter(nil)
                    await bridge.setSessionWorkspaceFilter(nil)
                }
            }
            .buttonStyle(.borderedProminent)
            .accessibilityIdentifier("projects.clearFilters")
        }
        .accessibilityIdentifier("projects.filteredEmpty")
    }

    private func projectLink(_ project: WorkspaceSummaryView, agentName: String?) -> some View {
        NavigationLink {
            ProjectSessionsView(
                hostId: hostId,
                project: project,
                agentName: agentName,
                bridge: bridge,
                selectedId: $selectedId,
                activeProjectScopeCwd: $activeProjectScopeCwd,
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
