// Host and session scoping, sorting, continuation, cached state, and stale-watch
// event filtering.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Host and session scope")
@MainActor
struct HostSessionScopeTests {
    private func makePreferences() -> PreferencesStore {
        PreferencesStore(directory: makeTempDirectory())
    }

    @Test("host list loads authorized Hosts and remembers selection")
    func loadsHosts() async {
        let service = StubSessionService()
        let preferences = makePreferences()
        let model = HostListModel(service: service, preferences: preferences)
        await model.load()

        #expect(model.loadState == .loaded)
        #expect(model.hosts.map(\.hostId) == ["studio-mac", "travel-laptop"])
        model.select("travel-laptop")
        #expect(model.selectedHostId == "travel-laptop")
        #expect(preferences.value.lastHostId == "travel-laptop")
    }

    @Test("host load failure is localized")
    func hostLoadFailure() async {
        let service = StubSessionService()
        service.hostsHandler = { throw SessionServiceError(.hostOffline) }
        let model = HostListModel(service: service, preferences: makePreferences())
        await model.load()

        #expect(model.loadState == .failed(.hostOffline))
        #expect(model.errorKey == .errorHostOffline)
    }

    @Test("sessions are scoped to the Host and sorted by recent activity")
    func sessionsSorted() async {
        let service = StubSessionService()
        let model = SessionListModel(service: service, preferences: makePreferences())
        await model.load(hostId: "studio-mac")

        #expect(model.sessions.first?.sessionId == "s-001")
        #expect(model.sessions.map(\.sessionId) == ["s-001", "s-002", "s-003", "s-legacy"])
        #expect(model.isShowingCached == false)
        #expect(model.continueSession == nil)
    }

    @Test("the Agent filter keeps session ownership and Host scope")
    func filtersSessionsByAgent() async {
        let service = StubSessionService()
        let codex = SessionAgentChoice(id: "agent-a", name: "Codex")
        let dsh = SessionAgentChoice(id: "agent-b", name: "DSH")
        let first = SessionSummary(
            sessionId: "s-1", title: "First", updatedAtUnixMs: 300, cwd: "/work", agentId: codex.id
        )
        let second = SessionSummary(
            sessionId: "s-2", title: "Second", updatedAtUnixMs: 200, cwd: "/work", agentId: dsh.id
        )
        let legacy = SessionSummary(sessionId: "old", title: "Old", updatedAtUnixMs: 100, cwd: "/work")
        service.sessionsHandler = { _ in [first, second, legacy] }
        service.sessionAgentsHandler = { hostId in hostId == "studio-mac" ? [dsh, codex] : [] }
        let model = SessionListModel(service: service, preferences: makePreferences())

        await model.load(hostId: "studio-mac")
        await model.loadAgents(hostId: "studio-mac")
        #expect(model.agentChoices == [codex, dsh])
        #expect(model.agentName(for: second) == "DSH")
        #expect(model.visibleSessions == [first, second, legacy])
        model.selectedAgentId = dsh.id
        #expect(model.workspaceGroups.flatMap(\.sessions) == [second])

        await model.load(hostId: "travel-laptop")
        await model.loadAgents(hostId: "travel-laptop")
        #expect(model.selectedAgentId == nil)
        #expect(model.agentName(for: second) == nil)
        #expect(model.visibleSessions == [first, second, legacy])

        await model.load(hostId: "studio-mac")
        #expect(model.selectedAgentId == nil)
        model.selectedAgentId = dsh.id
        service.sessionAgentsHandler = { _ in [codex] }
        await model.loadAgents(hostId: "studio-mac")
        #expect(model.selectedAgentId == nil)
        #expect(model.visibleSessions == [first, second, legacy])
    }

    @Test("archived sessions stay hidden until the archived view is requested")
    func archivedSessions() async {
        let service = StubSessionService()
        service.sessionsHandler = { _ in [
            SessionSummary(sessionId: "live", title: "Live", updatedAtUnixMs: 300, cwd: "/work/a"),
            SessionSummary(
                sessionId: "archived",
                title: "Archived",
                updatedAtUnixMs: 200,
                cwd: "/work/a",
                archived: true
            ),
        ] }
        let preferences = makePreferences()
        preferences.update {
            $0.lastHostId = "studio-mac"
            $0.lastSessionId = "archived"
        }
        let model = SessionListModel(service: service, preferences: preferences)
        await model.load(hostId: "studio-mac")

        #expect(model.archivedCount == 1)
        #expect(model.workspaceGroups.flatMap(\.sessions).map(\.sessionId) == ["live"])
        // An archived last session is not offered for continuation while hidden.
        #expect(model.continueSession == nil)

        model.setShowsArchived(true)
        #expect(model.workspaceGroups.flatMap(\.sessions).map(\.sessionId) == ["live", "archived"])
        #expect(model.continueSession?.sessionId == "archived")
        #expect(preferences.value.showsArchivedSessions)

        // The choice survives a fresh model over the same preferences.
        let restored = SessionListModel(service: service, preferences: preferences)
        #expect(restored.showsArchived)
        restored.setShowsArchived(false)
        #expect(!preferences.value.showsArchivedSessions)
    }

    @Test("an offline Host lists cached sessions with an explicit indicator")
    func cachedSessions() async {
        let service = StubSessionService()
        service.sessionsHandler = { _ in throw SessionServiceError(.hostOffline) }
        let model = SessionListModel(service: service, preferences: makePreferences())
        await model.load(hostId: "travel-laptop")

        #expect(model.loadState == .loaded)
        #expect(model.isShowingCached)
        #expect(model.sessions.map(\.sessionId) == ["s-101", "s-102"])
    }

    @Test("an empty session list reports the loaded empty state")
    func emptySessions() async {
        let service = StubSessionService()
        service.sessionsHandler = { _ in [] }
        let model = SessionListModel(service: service, preferences: makePreferences())
        await model.load(hostId: "studio-mac")

        #expect(model.isEmpty)
        #expect(model.loadState == .loaded)
    }

    @Test("the last opened session is offered only for its own Host")
    func continuationIsHostScoped() async {
        let service = StubSessionService()
        let preferences = makePreferences()
        let model = SessionListModel(service: service, preferences: preferences)
        await model.load(hostId: "studio-mac")
        let session = model.sessions[1]
        model.rememberOpened(session)

        #expect(model.continueSession?.sessionId == session.sessionId)
        #expect(model.isLastOpened(session))

        await model.load(hostId: "travel-laptop")
        #expect(model.continueSession == nil)
        #expect(!model.isLastOpened(session))
    }

}
