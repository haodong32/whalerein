// Shell and session-list bootstrap tests through AppStateBridge.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Shell bridge")
@MainActor
struct ShellBridgeTests {
    @Test("sessions.multi-workspace scenario exposes paired hosts and loads sessions")
    func multiWorkspaceLoadsHostsAndSessions() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let host = try #require(bridge.shell?.hosts.first)
        await bridge.loadSessions(hostId: host.hostId)
        #expect(bridge.sessionHostId == host.hostId)
        #expect(bridge.displayState == .content)
        #expect(!bridge.sessionRows.isEmpty)
        #expect(bridge.showsArchived == false)
        #expect(bridge.suggestedCreateCwd == "/work/")
    }

    @Test("a confirmed create is located through Core's session list")
    func createdSessionRowComesFromCore() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        await bridge.loadCreateSupport(hostId: hostId)
        #expect(bridge.canCreateSession(hostId: hostId))
        let agentId = try #require(bridge.sessionAgents.first?.agentId)

        let sessionId = try #require(
            await bridge.createSession(
                hostId: hostId,
                request: SessionCreateRequest(
                    cwd: "/work/alpha",
                    workspaceId: nil,
                    agentPreset: nil,
                    preferredSessionId: nil,
                    instanceId: agentId
                )
            )
        )
        let row = try #require(await bridge.createdSessionRow(hostId: hostId, sessionId: sessionId))

        #expect(row.hostId == hostId)
        #expect(row.sessionId == sessionId)
        #expect(row.agentName != nil)
        #expect(row.workspaceName == "alpha")
        #expect(bridge.sessionRows.contains { $0.sessionId == sessionId })
    }

    @Test("unknown scenario id throws unknownScenario")
    func unknownScenarioThrows() {
        #expect(throws: FfiError.self) {
            _ = try AppStateBridge.scenario("does-not-exist")
        }
    }
}
