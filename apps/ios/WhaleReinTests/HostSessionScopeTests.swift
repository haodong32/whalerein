// Tests for Host-scoped session lists and the unified connection presentation.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Host session scope bridge")
@MainActor
struct HostSessionScopeTests {
    @Test("loading sessions scopes rows to the requested host")
    func scopesToRequestedHost() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        #expect(bridge.sessionHostId == hostId)
        #expect(bridge.displayState == .content)
        #expect(bridge.sessionRows.allSatisfy { $0.hostId == hostId })
    }

    @Test("host presentation combines Host status, live Agents and cached mode")
    func connectionPresentationCombinesHostAndAgents() {
        let online = summary(agentId: "dsh", name: "DSH", isOnline: true)
        let offline = summary(agentId: "codex", name: "Codex", isOnline: false)

        #expect(
            AppStateBridge.connectionPresentation(
                status: .connected, agents: [online], showingCached: false
            ) == .healthy(agentCount: 1)
        )
        #expect(
            AppStateBridge.connectionPresentation(
                status: .offline, agents: [online], showingCached: true
            ) == .hostOffline(cached: true)
        )
        #expect(
            AppStateBridge.connectionPresentation(
                status: .connecting, agents: [], showingCached: false
            ) == .connecting
        )
        #expect(
            AppStateBridge.connectionPresentation(
                status: .unavailable("revoked"), agents: [online], showingCached: false
            ) == .terminal(code: "revoked")
        )
        #expect(
            AppStateBridge.connectionPresentation(
                status: .connected, agents: [offline], showingCached: false
            ) == .agentOffline(name: "Codex")
        )
    }

    @Test("live host presentation reports Core's online Agent count")
    func livePresentationReportsAgentCount() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)

        let presentation = bridge.sessionConnectionPresentation(hostId: hostId)
        #expect(presentation.isHealthy)
        if case let .healthy(agentCount) = presentation {
            #expect(agentCount == bridge.sessionAgents.filter(\.isOnline).count)
        }
    }

    private func summary(
        agentId: String,
        name: String,
        isOnline: Bool
    ) -> SessionListAgentSummary {
        SessionListAgentSummary(
            agentId: agentId,
            name: name,
            origin: "dsh",
            isOnline: isOnline,
            needsConfirmationCount: 0
        )
    }
}
