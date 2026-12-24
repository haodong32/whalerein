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
}
