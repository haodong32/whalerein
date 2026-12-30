// Tests for Host-scoped session lists and the unified connection presentation.

import Foundation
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

    @Test("a concurrent Host refresh waits for the in-flight load")
    func concurrentHostRefreshWaits() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        bridge.hostsLoadStatus = .loading
        let gate = AsyncStream<Void>.makeStream()
        bridge.hostsLoadTask = Task {
            for await _ in gate.stream { break }
            bridge.hostsLoadStatus = .ready
        }
        let completion = AsyncStream<Void>.makeStream()
        let second = Task {
            await bridge.loadHosts()
            completion.continuation.yield()
        }

        let finishedBeforeRelease = await withTaskGroup(of: Bool.self) { group in
            group.addTask {
                for await _ in completion.stream { return true }
                return false
            }
            group.addTask {
                try? await Task.sleep(for: .milliseconds(50))
                return false
            }
            let first = await group.next() ?? false
            group.cancelAll()
            return first
        }
        #expect(
            !finishedBeforeRelease,
            "a second loadHosts must wait for the in-flight refresh instead of returning with stale hosts"
        )

        gate.continuation.yield()
        await second.value
        #expect(bridge.hostsLoadStatus == .ready)
    }

    @Test("live host presentation reports Core's online Agent count")
    func livePresentationReportsAgentCount() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)

        let presentation = try #require(bridge.sessionConnectionPresentation)
        #expect(presentation.isHealthy)
        if case let .healthy(agentCount) = presentation {
            #expect(agentCount == UInt32(bridge.sessionAgents.filter(\.isOnline).count))
        }
    }

    @Test("another Host does not inherit the previous Host's Agents pill or sheet rows")
    func agentProjectionIsScopedToTheDisplayedHost() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let first = try #require(bridge.hosts.first?.hostId)
        let second = "host-not-loaded-yet"
        #expect(second != first)
        await bridge.loadSessions(hostId: first)
        #expect(bridge.sessionHostId == first)
        #expect(!bridge.sessionAgents.isEmpty)
        #expect(bridge.sessionAgents(forHost: first) == bridge.sessionAgents)
        #expect(
            bridge.sessionAgents(forHost: second).isEmpty,
            "a Host that has not loaded its session list must not show the previous Host's Agent status"
        )
    }

    @Test("Agents pill counts only enabled Agents in both its ready and all-online labels")
    func agentsPillExcludesDisabledAgentsFromItsDenominator() {
        func agent(
            _ id: String,
            _ availability: AgentAvailability,
            online: Bool
        ) -> SessionListAgentSummary {
            SessionListAgentSummary(
                agentId: id,
                name: id,
                origin: "dsh",
                isOnline: online,
                availability: availability,
                needsConfirmationCount: 0
            )
        }
        let mixed = [
            agent("online", .online, online: true),
            agent("unavailable", .unavailable, online: false),
            agent("offline", .offline, online: false),
            agent("disabled", .disabled, online: false)
        ]
        let ready = String(
            format: NSLocalizedString("sessions.agents.pill.ready", comment: ""),
            1,
            3
        )
        #expect(SessionAgentsSummaryPill(agents: mixed, onTap: {}).label == ready)
        let allOnline = [
            agent("one", .online, online: true),
            agent("two", .online, online: true),
            agent("three", .online, online: true),
            agent("disabled", .disabled, online: false)
        ]
        let allReady = String(
            format: NSLocalizedString("sessions.agents.pill.count", comment: ""),
            3
        )
        #expect(SessionAgentsSummaryPill(agents: allOnline, onTap: {}).label == allReady)
    }

    @Test("Agents pill hides when all enabled Agents are online and shows on degraded or all-disabled states")
    func agentsPillVisibilityShowsOnlyWhenDegraded() {
        func agent(
            _ id: String,
            _ availability: AgentAvailability,
            online: Bool
        ) -> SessionListAgentSummary {
            SessionListAgentSummary(
                agentId: id,
                name: id,
                origin: "dsh",
                isOnline: online,
                availability: availability,
                needsConfirmationCount: 0
            )
        }
        #expect(!SessionAgentsSummaryPill.shouldShow(for: []))
        #expect(!SessionAgentsSummaryPill.shouldShow(for: [agent("a", .online, online: true)]))
        #expect(!SessionAgentsSummaryPill.shouldShow(for: [
            agent("a", .online, online: true),
            agent("b", .online, online: true)
        ]))
        #expect(!SessionAgentsSummaryPill.shouldShow(for: [
            agent("a", .online, online: true),
            agent("b", .disabled, online: false)
        ]))
        #expect(SessionAgentsSummaryPill.shouldShow(for: [
            agent("a", .online, online: true),
            agent("b", .offline, online: false)
        ]))
        #expect(SessionAgentsSummaryPill.shouldShow(for: [
            agent("a", .online, online: true),
            agent("b", .unavailable, online: false)
        ]))
        #expect(SessionAgentsSummaryPill.shouldShow(for: [
            agent("a", .disabled, online: false)
        ]))
    }
}
