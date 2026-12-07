// Session list presentation state: Host-scoped, sorted by recent activity, with
// a last-session continuation affordance and a cached/offline indicator.
// Concurrent load requests coalesce to the latest requested Host instead of the
// older in-flight request winning; cached state clears as soon as a live load
// succeeds.

import Foundation
import Observation

@MainActor
@Observable
final class SessionListModel {
    enum LoadState: Equatable {
        case idle
        case loading
        case loaded
        case failed(AppErrorCode)
    }

    /// One business state for the switcher lists; this model owns the session
    /// part and the cached indicator.
    private(set) var state = SessionsState()

    var sessions: [SessionSummary] { state.sessions.value ?? snapshots[hostId]?.sessions ?? [] }
    var isShowingCached: Bool {
        if case .failed = state.sessions, hasSavedSnapshot { return true }
        return state.sessions.value != nil ? state.showingCached : (snapshots[hostId]?.cached ?? false)
    }
    var hasSavedSnapshot: Bool { snapshots[hostId] != nil }
    var hostId: String { state.hostId }
    var loadState: LoadState { Self.legacy(state.sessions) }
    var errorKey: L10nKey? { state.sessions.error.map { L10nKey.errorKey(for: $0) } }

    private static func legacy(_ load: Load<[SessionSummary]>) -> LoadState {
        switch load {
        case .idle: .idle
        case .loading: .loading
        case .loaded: .loaded
        case .failed(let code): .failed(code)
        }
    }

    private let service: any SessionService
    private let preferences: PreferencesStore

    /// Whether the switcher shows sessions the source reports as archived.
    private(set) var showsArchived: Bool

    private var isLoadInFlight = false
    private var reloadRequested = false
    private var requestedHostId = ""
    private var waiters: [CheckedContinuation<Void, Never>] = []
    private var snapshots: [String: (sessions: [SessionSummary], cached: Bool)] = [:]
    private var cacheGeneration: UInt64 = 0
    var agentChoices: [SessionAgentChoice] { state.agentsByHost[hostId] ?? [] }

    var selectedAgentId: String? {
        get { state.selectedAgentId }
        set { state = SessionsReduce.reduce(state, .agentSelected(newValue)) }
    }

    func agentName(for session: SessionSummary) -> String? {
        guard let id = session.agentId else { return nil }
        return agentChoices.first { $0.id == id }?.name
    }

    func loadAgents(hostId: String) async {
        let generation = cacheGeneration
        guard let agents = try? await service.sessionAgents(hostId: hostId),
              !Task.isCancelled, generation == cacheGeneration else { return }
        let sorted = agents.sorted {
            $0.name.localizedStandardCompare($1.name) == .orderedAscending
        }
        state = SessionsReduce.reduce(state, .agentsLoaded(hostId: hostId, agents: sorted))
    }

    init(service: any SessionService, preferences: PreferencesStore) {
        self.service = service
        self.preferences = preferences
        showsArchived = preferences.value.showsArchivedSessions
    }

    /// Rows the switcher renders: archived sessions only appear on request.
    var visibleSessions: [SessionSummary] {
        sessions.filter { session in
            (showsArchived || !session.archived)
                && (selectedAgentId == nil || selectedAgentId == session.agentId)
        }
    }

    var archivedCount: Int {
        sessions.reduce(0) { $0 + ($1.archived ? 1 : 0) }
    }

    func setShowsArchived(_ value: Bool) {
        guard value != showsArchived else { return }
        showsArchived = value
        preferences.update { $0.showsArchivedSessions = value }
    }

    /// Sessions grouped by workspace for the switcher. A single workspace
    /// yields one group so callers can decide whether to show section headers.
    var workspaceGroups: [WorkspaceGroup] {
        WorkspaceGrouping.groups(for: visibleSessions, otherName: L10n.sessionsWorkspaceOther.string)
    }

    var hasMultipleWorkspaces: Bool { workspaceGroups.count > 1 }

    var continueSession: SessionSummary? {
        guard let last = preferences.value.lastSessionId else { return nil }
        return visibleSessions.first { $0.sessionId == last }
    }

    var isEmpty: Bool { loadState == .loaded && visibleSessions.isEmpty }

    func load(hostId: String) async {
        state = SessionsReduce.reduce(state, .sessionsLoadStarted(hostId: hostId))
        requestedHostId = hostId
        if isLoadInFlight {
            reloadRequested = true
            await withCheckedContinuation { continuation in
                waiters.append(continuation)
            }
            return
        }
        isLoadInFlight = true
        var shouldReload = true
        while shouldReload {
            reloadRequested = false
            await fetch(hostId: requestedHostId)
            shouldReload = reloadRequested
        }
        isLoadInFlight = false
        let pending = waiters
        waiters.removeAll()
        for waiter in pending {
            waiter.resume()
        }
    }

    /// Reuses a snapshot only for the Host that produced it.
    @discardableResult
    func restoreSnapshot(hostId: String) -> Bool {
        guard let snapshot = snapshots[hostId] else { return false }
        requestedHostId = hostId
        reloadRequested = false
        state = SessionsReduce.reduce(state, .sessionsLoadStarted(hostId: hostId))
        state = SessionsReduce.reduce(state, .sessionsLoaded(snapshot.sessions, cached: snapshot.cached))
        return true
    }

    func rememberOpened(_ session: SessionSummary) {
        preferences.update {
            $0.lastHostId = hostId
            $0.lastSessionId = session.sessionId
            $0.lastSessionTitle = session.title
        }
    }

    func isLastOpened(_ session: SessionSummary) -> Bool {
        preferences.value.lastSessionId == session.sessionId
            && preferences.value.lastHostId == hostId
    }

    func reset() {
        state = SessionsReduce.reduce(state, .reset)
        snapshots.removeAll()
        cacheGeneration &+= 1
        requestedHostId = ""
        reloadRequested = false
    }

    private func fetch(hostId: String) async {
        let generation = cacheGeneration
        state = SessionsReduce.reduce(state, .sessionsLoadStarted(hostId: hostId))
        do {
            let loaded = try await service.sessions(hostId: hostId)
            apply(loaded, hostId: hostId, generation: generation)
        } catch {
            let code = (error as? SessionServiceError)?.code ?? .internalError
            if code == .hostOffline {
                do {
                    let cached = try await service.cachedSessions(hostId: hostId)
                    apply(cached, hostId: hostId, generation: generation, cached: true)
                } catch {
                    fail(error, hostId: hostId, generation: generation)
                }
            } else {
                fail(error, hostId: hostId, generation: generation)
            }
        }
    }

    private func apply(_ loaded: [SessionSummary], hostId: String, generation: UInt64, cached: Bool = false) {
        guard generation == cacheGeneration else { return }
        let sorted = loaded.sorted { lhs, rhs in
            if lhs.updatedAtUnixMs == rhs.updatedAtUnixMs {
                return lhs.sessionId < rhs.sessionId
            }
            return lhs.updatedAtUnixMs > rhs.updatedAtUnixMs
        }
        snapshots[hostId] = (sorted, cached)
        guard requestedHostId == hostId else { return }
        state = SessionsReduce.reduce(state, .sessionsLoaded(sorted, cached: cached))
    }

    private func fail(_ error: Error, hostId: String, generation: UInt64) {
        guard generation == cacheGeneration, requestedHostId == hostId else { return }
        let code = (error as? SessionServiceError)?.code ?? .internalError
        state = SessionsReduce.reduce(state, .sessionsFailed(code))
    }
}
