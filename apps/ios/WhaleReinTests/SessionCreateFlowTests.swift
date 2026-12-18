// Tests for the create-sheet flow across Core's session list filters.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Session create flow")
@MainActor
struct SessionCreateFlowTests {
    @Test("a confirmed create opens the new conversation while a search hides its row")
    func createOpensSessionHiddenBySearch() async throws {
        SessionCreateMemory.clearAll()
        defer { SessionCreateMemory.clearAll() }
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        await bridge.loadCreateSupport(hostId: hostId)
        try await bridge.dispatch(.searchSessions(query: "Alpha"))
        bridge.refresh(.sessionList)
        #expect(bridge.sessionRows.map(\.sessionId) == ["session-a", "session-b"])
        // The create sheet restores the remembered folder /work/beta, which
        // the active "Alpha" search does not match.
        SessionCreateMemory.save(hostId: hostId, agentId: nil, cwd: "/work/beta")

        var opened: (hostId: String, sessionId: String)?
        let view = SessionCreateView(
            hostId: hostId,
            bridge: bridge,
            openConversation: { hostId, sessionId in
                opened = (hostId, sessionId)
            }
        )
        await view.submit()

        let target = try #require(opened, "a confirmed create must open the new conversation")
        #expect(target.hostId == hostId)
        #expect(target.sessionId.hasPrefix("session-created-"))
        #expect(target.sessionId == bridge.sessionManagement?.create.sessionId)
        #expect(bridge.sessionQuery == "Alpha", "the accepted create must not rewrite the active search")
        #expect(bridge.lastErrorCode == nil)
        #expect(!bridge.sessionRows.contains { $0.sessionId == target.sessionId })

        // Core's inventory still opens the filtered-out row by identity.
        await bridge.openConversation(hostId: target.hostId, sessionId: target.sessionId, title: "")
        #expect(bridge.openSessionId == target.sessionId)
        #expect(bridge.conversation?.session?.sessionId == target.sessionId)
    }

    @Test("a confirmed create opens the new conversation while a project scope hides its row")
    func createOpensSessionHiddenByWorkspaceFilter() async throws {
        SessionCreateMemory.clearAll()
        defer { SessionCreateMemory.clearAll() }
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        await bridge.loadCreateSupport(hostId: hostId)
        await bridge.setSessionWorkspaceFilter("/work/alpha")
        #expect(bridge.cwdFilter == "/work/alpha")

        // The user switches the create sheet to /work/beta while the project
        // scope remains /work/alpha.
        var opened: (hostId: String, sessionId: String)?
        let view = SessionCreateView(
            hostId: hostId,
            initialCwd: "/work/beta",
            bridge: bridge,
            openConversation: { hostId, sessionId in
                opened = (hostId, sessionId)
            }
        )
        await view.submit()

        let target = try #require(opened, "a confirmed create must open the new conversation")
        #expect(target.hostId == hostId)
        #expect(target.sessionId.hasPrefix("session-created-"))
        #expect(target.sessionId == bridge.sessionManagement?.create.sessionId)
        #expect(bridge.cwdFilter == "/work/alpha", "the accepted create must not rewrite the project scope")
        #expect(bridge.lastErrorCode == nil)
        #expect(!bridge.sessionRows.contains { $0.sessionId == target.sessionId })

        await bridge.openConversation(hostId: target.hostId, sessionId: target.sessionId, title: "")
        #expect(bridge.openSessionId == target.sessionId)
        #expect(bridge.conversation?.session?.sessionId == target.sessionId)
    }
}
