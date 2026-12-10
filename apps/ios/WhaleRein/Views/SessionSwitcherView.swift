import SwiftUI
import WhaleReinMobile

/// Reusable Host/session list. Both presentations use the same actions, states
/// and accessibility identifiers.
struct SessionSwitcherContent: View {
    let models: SessionSwitcherModels
    let actions: SessionSwitcherActions
    var style: SessionSwitcherStyle = .sheet
    @Binding var managementSheet: SessionManagementSheet?

    @Environment(\.runtimeDisplayContext) private var runtimeDisplayContext

    private var listSnapshot: SessionListSnapshot? { models.appState?.sessionList }
    private var visibleSessions: [SessionRow] { models.appState?.visibleSessions ?? [] }
    private var workspaceGroups: [WorkspaceGroupView] { models.appState?.workspaceGroups ?? [] }
    private var showsWorkspaceHeaders: Bool { workspaceGroups.count > 1 }
    private var isShowingCached: Bool { listSnapshot?.showingCached ?? false }
    private var archivedCount: Int { Int(listSnapshot?.archivedCount ?? 0) }
    private var showsArchived: Bool { listSnapshot?.showsArchived ?? false }

    var body: some View {
        list
            .modifier(SwitcherListStyle(style: style))
            .refreshable {
                await actions.refresh()
                await loadSwitcherMetadata()
            }
            .task(id: models.appState?.selectedHostId) {
                if models.appState?.hostsLoadStatus == .idle || listSnapshot?.status == .idle || listSnapshot == nil {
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
                            bridge: models.appState,
                            openConversation: actions.openConversation,
                            refresh: actions.refresh
                        )
                    case .details(let hostId, let session, let cached):
                        SessionDetailsView(
                            hostId: hostId,
                            session: session,
                            cached: cached,
                            bridge: models.appState,
                            openConversation: actions.openConversation,
                            refresh: actions.refresh
                        )
                    case .fork(let hostId, let session):
                        SessionForkView(
                            hostId: hostId,
                            session: session,
                            bridge: models.appState,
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
        async let agents: Void = models.appState?.loadSessionAgents(hostId: host.hostId) ?? ()
        await models.appState?.loadCreateSupport(hostId: host.hostId)
        await agents
    }

    // MARK: - Sessions

    @ViewBuilder
    private var sessionSections: some View {
        if isShowingCached {
            Section {
                Label(L10n.sessionsCached.key, systemImage: "internaldrive")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("sessions.cached")
            }
        }

        if !visibleSessions.isEmpty, listSnapshot?.status == .failed {
            if let error = listSnapshot?.error {
                sessionError(AppStateBridge.appErrorCode(error.code))
            }
            loadedSessionSections
        } else {
            sessionLoadState
        }
    }

    @ViewBuilder
    private var sessionLoadState: some View {
        switch listSnapshot?.status ?? .idle {
        case .idle, .loading:
            Section {
                HStack(spacing: 10) {
                    ProgressView()
                    Text(L10n.sessionsLoading.key)
                        .foregroundStyle(.secondary)
                }
                .accessibilityIdentifier("sessions.loading")
            }
        case .failed:
            let code = listSnapshot?.error.map { AppStateBridge.appErrorCode($0.code) } ?? .internalError
            sessionError(code)
        case .ready:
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
        if visibleSessions.isEmpty {
            Section {
                Text(L10n.sessionsEmpty.key)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("sessions.empty")
            }
        } else if showsWorkspaceHeaders {
            ForEach(workspaceGroups) { group in
                Section {
                    sessionRows(in: group)
                } header: {
                    Label {
                        Text(verbatim: group.name.isEmpty ? L10n.sessionsWorkspaceOther.string : group.name)
                    } icon: {
                        Image(systemName: "folder")
                    }
                    .accessibilityLabel(Text(workspaceAccessibilityLabel(group)))
                }
            }
        } else {
            Section {
                sessionRows(in: workspaceGroups.first)
            } header: {
                Text(L10n.sessionsTitle.key)
            }
        }
    }

    @ViewBuilder
    private var archivedToggle: some View {
        if archivedCount > 0 || showsArchived {
            Section {
                Toggle(isOn: Binding(
                    get: { showsArchived },
                    set: { models.appState?.setShowsArchived($0) }
                )) {
                    Label(L10n.sessionsShowArchived.key, systemImage: "archivebox")
                }
                .accessibilityIdentifier("sessions.archivedToggle")
            }
        }
    }

    @ViewBuilder
    private func sessionRows(in group: WorkspaceGroupView?) -> some View {
        if let group, let bridge = models.appState {
            ForEach(bridge.sessions(in: group)) { session in
                row(for: session)
            }
        }
    }

    private func row(for session: SessionRow) -> some View {
        let hostId = models.appState?.sessionHostId ?? ""
        let cached = isShowingCached
        let agents = models.appState?.sessionAgents ?? []
        let showsAgent = agents.count > 1 && models.appState?.selectedAgentId == nil
        let agentName = showsAgent ? models.appState?.agentName(for: session) : nil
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

    private func workspaceAccessibilityLabel(_ group: WorkspaceGroupView) -> String {
        let name = group.name.isEmpty ? L10n.sessionsWorkspaceOther.string : group.name
        guard let path = group.path else { return name }
        return "\(name), \(path)"
    }
}
