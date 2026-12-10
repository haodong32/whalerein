// Shell and session-list bootstrap tests through AppStateBridge.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Shell bridge")
@MainActor
struct AppShellModelTests {
    @Test("sessions.multi-workspace scenario exposes paired hosts and loads sessions")
    func multiWorkspaceLoadsHostsAndSessions() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let host = try #require(bridge.shell?.hosts.first)
        await bridge.loadSessions(hostId: host.hostId)
        #expect(bridge.sessionHostId == host.hostId)
        #expect(bridge.sessionList?.status == .ready)
        #expect(!bridge.visibleSessions.isEmpty)
        #expect(bridge.sessionList?.showsArchived == false)
    }

    @Test("unknown scenario id throws unknownScenario")
    func unknownScenarioThrows() {
        #expect(throws: FfiError.self) {
            _ = try AppStateBridge.scenario("does-not-exist")
        }
    }
}
