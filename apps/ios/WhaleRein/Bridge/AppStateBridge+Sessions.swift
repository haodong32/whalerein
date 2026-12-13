// Host connectivity, session list, workspace grouping, and session management
// helpers on AppStateBridge.

import Foundation
import WhaleReinMobile

@MainActor
extension AppStateBridge {
    // MARK: - Hosts & connectivity

    var hosts: [HostRow] { shell?.hosts ?? [] }

    func host(_ hostId: String) -> HostRow? {
        hosts.first { $0.hostId == hostId }
    }

    func loadHosts() async {
        guard hostsLoadStatus != .loading else { return }
        hostsLoadStatus = .loading
        do {
            try await dispatch(.refreshShell)
            refresh(.shell)
            hostsLoadError = nil
            hostsLoadStatus = .ready
        } catch {
            refresh(.shell)
            if hosts.isEmpty {
                hostsLoadError = error.appErrorCode
                hostsLoadStatus = .failed
            } else {
                hostsLoadStatus = .ready
            }
        }
    }

    func selectHost(_ hostId: String) {
        guard hosts.contains(where: { $0.hostId == hostId }) else { return }
        selectedHostId = hostId
    }

    /// Persist Core's default computer and re-project the shell.
    func selectDefaultHost(_ hostId: String) async {
        do {
            try await dispatch(.selectDefaultHost(hostId: hostId))
            refresh(.shell)
        } catch {
            lastErrorCode = (error as? FfiError)?.code ?? .internal
        }
    }

    func hasHostSnapshot(_ hostId: String) -> Bool {
        guard let host = host(hostId) else { return false }
        return host.connectionState != nil || host.connectionCode != nil
    }

    func hostStatus(for hostId: String) -> HostConnectionStatus {
        guard let host = host(hostId), let state = host.connectionState else { return .unknown }
        return HostConnectionStatus(state: state, code: host.connectionCode)
    }

    func hostStatus(for hostId: String, fallbackOnline: Bool) -> HostConnectionStatus {
        guard hasHostSnapshot(hostId) else {
            return fallbackOnline ? .connected : .offline
        }
        return hostStatus(for: hostId)
    }

    func startHostMonitor(hostIds: [String]) {
        hostMonitorGeneration &+= 1
        let generation = hostMonitorGeneration
        let previous = hostMonitorTask
        previous?.cancel()
        hostMonitorTask = Task { [weak self] in
            await previous?.value
            guard let self, !Task.isCancelled, self.hostMonitorGeneration == generation else { return }
            try? await self.dispatch(.startHostMonitor(hostIds: hostIds))
        }
    }

    func stopHostMonitor() {
        hostMonitorGeneration &+= 1
        let generation = hostMonitorGeneration
        let previous = hostMonitorTask
        previous?.cancel()
        hostMonitorTask = Task { [weak self] in
            await previous?.value
            guard let self, self.hostMonitorGeneration == generation else { return }
            try? await self.dispatch(.stopHostMonitor)
        }
    }

    // MARK: - Session list

    var sessionHostId: String { sessionList?.hostId ?? "" }
    var sessionRows: [SessionRow] { sessionList?.rows ?? [] }

    var visibleSessions: [SessionRow] {
        let rows = sessionRows
        guard let selectedAgentId else { return rows }
        return rows.filter { $0.agentId == selectedAgentId }
    }

    var workspaceGroups: [WorkspaceGroupView] {
        guard let list = sessionList else { return [] }
        guard selectedAgentId != nil else { return list.groups }
        let visibleIds = Set(visibleSessions.map(\.sessionId))
        return list.groups.compactMap { group in
            let ids = group.sessionIds.filter { visibleIds.contains($0) }
            guard !ids.isEmpty else { return nil }
            return WorkspaceGroupView(id: group.id, name: group.name, path: group.path, sessionIds: ids)
        }
    }

    /// Core-projected folder name for one session (handles Windows paths and
    /// trailing separators). Views must not re-derive it from `cwd`.
    func workspaceName(forSessionId id: String) -> String? {
        sessionList?.groups.first { $0.sessionIds.contains(id) }?.name
    }

    /// Core-projected default parent directory for creating a new session.
    var suggestedCreateCwd: String {
        sessionList?.suggestedCreateCwd ?? "/"
    }

    func sessions(in group: WorkspaceGroupView) -> [SessionRow] {
        let byId = Dictionary(uniqueKeysWithValues: visibleSessions.map { ($0.sessionId, $0) })
        return group.sessionIds.compactMap { byId[$0] }
    }

    var sessionAgents: [AppSessionAgent] {
        guard let mgmt = sessionManagement, mgmt.agentsHostId == sessionHostId else { return [] }
        return mgmt.agents
    }

    func agentName(for session: SessionRow) -> String? {
        guard let id = session.agentId else { return nil }
        return sessionAgents.first { $0.agentId == id }?.name
    }

    func loadSessions(hostId: String) async {
        try? await dispatch(.loadSessions(hostId: hostId))
        refresh(.sessionList)
    }

    func setShowsArchived(_ shows: Bool) {
        dispatchIgnoringFailure(.setShowsArchived(showsArchived: shows))
    }

    func loadSessionAgents(hostId: String) async {
        try? await dispatch(.loadSessionAgents(hostId: hostId))
        refresh(.sessionManagement)
    }

    // MARK: - Session management

    func canCreateSession(hostId: String) -> Bool {
        guard let mgmt = sessionManagement, mgmt.agentsHostId == hostId || mgmt.hostId == hostId else {
            return false
        }
        return mgmt.canCreate
    }

    func createSupportKnown(hostId: String) -> Bool {
        guard let mgmt = sessionManagement, mgmt.agentsHostId == hostId || mgmt.hostId == hostId else {
            return false
        }
        return mgmt.createSupportedKnown
    }

    func agents(for hostId: String) -> [AppSessionAgent] {
        guard let mgmt = sessionManagement, mgmt.agentsHostId == hostId else { return [] }
        return mgmt.agents
    }

    func loadCreateSupport(hostId: String) async {
        try? await dispatch(.loadSessionCreateSupport(hostId: hostId))
        try? await dispatch(.loadSessionCreateAgents(hostId: hostId))
        refresh(.sessionManagement)
    }

    func loadSessionDetails(hostId: String, sessionId: String) async {
        try? await dispatch(.loadSessionDetails(session: SessionRef(hostId: hostId, sessionId: sessionId)))
        refresh(.sessionManagement)
    }

    func loadSessionModel(
        hostId: String,
        sessionId: String,
        includeCatalog: Bool = true,
        forceCatalog: Bool = false
    ) async {
        let key = "\(hostId)/\(sessionId)/\(includeCatalog)/\(forceCatalog)"
        guard inFlightModelLoadKey != key else { return }
        inFlightModelLoadKey = key
        defer {
            if inFlightModelLoadKey == key {
                inFlightModelLoadKey = nil
            }
        }
        let ref = SessionRef(hostId: hostId, sessionId: sessionId)
        let needsCatalog = forceCatalog
            || sessionManagement?.catalog == nil
            || sessionManagement?.hostId != hostId
            || sessionManagement?.session?.sessionId != sessionId
            || sessionManagement?.picker?.stale == true
        if includeCatalog, needsCatalog {
            try? await dispatch(.loadSessionModelCatalog(session: ref))
        }
        try? await dispatch(.loadSessionModel(session: ref))
        refresh(.sessionManagement)
    }

    func selectModel(
        hostId: String,
        sessionId: String,
        provider: String,
        model: String,
        effort: String?
    ) async {
        try? await dispatch(.selectModelAt(
            session: SessionRef(hostId: hostId, sessionId: sessionId),
            provider: provider,
            model: model,
            effort: effort
        ))
        refresh(.sessionManagement)
    }

    @discardableResult
    func createSession(hostId: String, request: SessionCreateRequest) async -> String? {
        do {
            try await dispatch(.createSession(hostId: hostId, request: request))
            refresh(.sessionManagement)
            return sessionManagement?.create.sessionId
        } catch {
            refresh(.sessionManagement)
            lastErrorCode = (error as? FfiError)?.code ?? .internal
            return nil
        }
    }

    func forkSession(hostId: String, sessionId: String) async {
        try? await dispatch(.forkSessionAt(session: SessionRef(hostId: hostId, sessionId: sessionId)))
        refresh(.sessionManagement)
    }
}
