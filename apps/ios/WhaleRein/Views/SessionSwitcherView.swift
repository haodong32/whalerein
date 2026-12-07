import SwiftUI

/// Reusable Host/session list. Both presentations use the same actions, states
/// and accessibility identifiers.
struct SessionSwitcherContent: View {
    let models: SessionSwitcherModels
    let actions: SessionSwitcherActions
    var style: SessionSwitcherStyle = .sheet
    @Binding var managementSheet: SessionManagementSheet?

    @Environment(\.runtimeDisplayContext) private var runtimeDisplayContext

    private var showsWorkspaceHeaders: Bool {
        models.sessions.hasMultipleWorkspaces
    }

    var body: some View {
        list
            .modifier(SwitcherListStyle(style: style))
            .refreshable {
                await actions.refresh()
                await loadSwitcherMetadata()
            }
            .task(id: models.hosts.selectedHostId) {
                if models.hosts.loadState == .idle || models.sessions.loadState == .idle {
                    await actions.refresh()
                }
                guard !Task.isCancelled else { return }
                await loadSwitcherMetadata()
            }
            .sheet(item: $managementSheet) { sheet in
                Group {
                    switch sheet {
                    case .create(let hostId):
                        SessionCreateView(
                            hostId: hostId,
                            management: models.management,
                            openConversation: actions.openConversation,
                            refresh: actions.refresh
                        )
                    case .details(let hostId, let session, let cached):
                        SessionDetailsView(
                            hostId: hostId,
                            session: session,
                            cached: cached,
                            management: models.management,
                            openConversation: actions.openConversation,
                            refresh: actions.refresh
                        )
                    case .fork(let hostId, let session):
                        SessionForkView(
                            hostId: hostId,
                            session: session,
                            management: models.management,
                            openConversation: actions.openConversation,
                            refresh: actions.refresh
                        )
                    }
                }
                .modifier(RuntimeContextMarker(
                    environment: runtimeDisplayContext.environment,
                    isFixture: runtimeDisplayContext.isFixture,
                    hidesDeveloperStatus: runtimeDisplayContext.hidesDeveloperStatus
                ))
                .privacyShieldFromEnvironment()
            }
    }

    private var list: some View {
        List {
            SessionSwitcherHostSection(
                models: models,
                actions: actions
            )
            sessionSections
        }
        .listSectionSpacing(.compact)
    }

    private func loadSwitcherMetadata() async {
        guard let host = models.currentHost else { return }
        let sessionList = models.sessions
        async let agents: Void = sessionList.loadAgents(hostId: host.hostId)
        await models.management.loadCreateSupport(hostId: host.hostId)
        await agents
    }
    // MARK: - Sessions

    @ViewBuilder
    private var sessionSections: some View {
        if models.sessions.isShowingCached {
            Section {
                Label(L10n.sessionsCached.key, systemImage: "internaldrive")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("sessions.cached")
            }
        }

        if models.sessions.hasSavedSnapshot && models.sessions.loadState != .loaded {
            if case .failed(let code) = models.sessions.loadState {
                sessionError(code)
            }
            loadedSessionSections
        } else {
            sessionLoadState
        }
    }

    @ViewBuilder
    private var sessionLoadState: some View {
        switch models.sessions.loadState {
        case .idle, .loading:
            Section {
                HStack(spacing: 10) {
                    ProgressView()
                    Text(L10n.sessionsLoading.key)
                        .foregroundStyle(.secondary)
                }
                .accessibilityIdentifier("sessions.loading")
            }
        case .failed(let code):
            sessionError(code)
        case .loaded:
            loadedSessionSections
        }
    }

    private func sessionError(_ code: AppErrorCode) -> some View {
        Section {
            VStack(alignment: .leading, spacing: 8) {
                Text(L10n.sessionsError.key)
                    .font(.headline)
                    .accessibilityIdentifier("sessions.error")
                Text(L10nKey.errorKey(for: code).key)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                Button(L10n.commonRetry.key) {
                    Task { await actions.refresh() }
                }
                .accessibilityIdentifier("sessions.retry")
            }
        }
    }

    @ViewBuilder
    private var loadedSessionSections: some View {
        archivedToggle
        if models.sessions.visibleSessions.isEmpty {
            Section {
                Text(L10n.sessionsEmpty.key)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("sessions.empty")
            }
        } else if showsWorkspaceHeaders {
            ForEach(models.sessions.workspaceGroups) { group in
                Section {
                    sessionRows(in: group)
                } header: {
                    Label {
                        Text(verbatim: group.name)
                    } icon: {
                        Image(systemName: "folder")
                    }
                    .accessibilityLabel(Text(workspaceAccessibilityLabel(group)))
                }
            }
        } else {
            Section {
                sessionRows(in: models.sessions.workspaceGroups.first)
            } header: {
                Text(L10n.sessionsTitle.key)
            }
        }
    }

    @ViewBuilder
    private var archivedToggle: some View {
        if models.sessions.archivedCount > 0 || models.sessions.showsArchived {
            Section {
                Toggle(isOn: Binding(
                    get: { models.sessions.showsArchived },
                    set: { models.sessions.setShowsArchived($0) }
                )) {
                    Label(L10n.sessionsShowArchived.key, systemImage: "archivebox")
                }
                .accessibilityIdentifier("sessions.archivedToggle")
            }
        }
    }

    @ViewBuilder
    private func sessionRows(in group: WorkspaceGroup?) -> some View {
        if let group {
            ForEach(group.sessions) { session in
                row(for: session)
            }
        }
    }

    private func row(for session: SessionSummary) -> some View {
        let hostId = models.sessions.hostId
        let cached = models.sessions.isShowingCached
        let showsAgent = models.sessions.agentChoices.count > 1 && models.sessions.selectedAgentId == nil
        let agentName = showsAgent ? models.sessions.agentName(for: session) : nil
        return HStack(spacing: 8) {
            Button {
                actions.selectSession(session)
            } label: {
                SwitcherSessionRow(
                    session: session,
                    hostId: hostId,
                    agentName: agentName,
                    isCurrent: models.currentConversation?.hostId == hostId
                        && models.currentConversation?.sessionId == session.sessionId
                )
            }
            .accessibilityIdentifier("session.row.\(session.sessionId)")

            Menu {
                Button {
                    managementSheet = .details(
                        hostId: hostId,
                        session: session,
                        cached: cached
                    )
                } label: {
                    Label(
                        L10nKey.sessionsDetailsTitle.string,
                        systemImage: "info.circle"
                    )
                }
                .accessibilityIdentifier("session.details.\(session.sessionId)")

                Button {
                    managementSheet = .fork(hostId: hostId, session: session)
                } label: {
                    Label(
                        L10nKey.sessionsForkAction.string,
                        systemImage: "arrow.triangle.branch"
                    )
                }
                .accessibilityIdentifier("session.fork.\(session.sessionId)")
            } label: {
                Image(systemName: "ellipsis.circle")
                    .font(.body)
                    .foregroundStyle(.secondary)
                    .accessibilityLabel(Text(L10nKey.sessionsForkAction.key))
            }
            .accessibilityIdentifier("session.menu.\(session.sessionId)")
        }
    }

    private func workspaceAccessibilityLabel(_ group: WorkspaceGroup) -> String {
        guard let path = group.path else { return group.name }
        return "\(group.name), \(path)"
    }
}
