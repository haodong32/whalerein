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
        // Session lists arrive before the Agent roster; a missing agents list
        // reports the Host alone instead of "0 Agents" or agent-offline.
        #expect(
            AppStateBridge.connectionPresentation(
                status: .connected, agents: nil, showingCached: false
            ) == .healthy(agentCount: nil)
        )
        #expect(
            AppStateBridge.connectionPresentation(
                status: .degraded, agents: nil, showingCached: true
            ) == .degraded(agentCount: nil)
        )
        #expect(
            AppStateBridge.connectionPresentation(
                status: .disconnected, agents: nil, showingCached: true
            ) == .hostOffline(cached: true)
        )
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

        let presentation = bridge.sessionConnectionPresentation(hostId: hostId)
        #expect(presentation.isHealthy)
        if case let .healthy(agentCount) = presentation {
            #expect(agentCount == bridge.sessionAgents.filter(\.isOnline).count)
        }
    }

    @Test("cached session list while syncing shows connecting instead of Online · 0 Agents")
    func cachedSessionListWhileSyncingShowsConnecting() {
        let cachedLoading = makeSessionListSnapshot(
            displayState: .content,
            showingCached: true,
            agents: []
        )

        // Cloud directory reports host.online == true before monitor handshake completes.
        #expect(
            AppStateBridge.sessionConnectionPresentation(
                hasHostSnapshot: false,
                rawStatus: .connected,
                snapshot: cachedLoading
            ) == .connecting
        )

        // Monitor connected, but live session/agent inventory is still loading over cached rows.
        #expect(
            AppStateBridge.sessionConnectionPresentation(
                hasHostSnapshot: true,
                rawStatus: .connected,
                snapshot: cachedLoading
            ) == .connecting
        )

        // Confirmed offline with cached rows keeps the offline-cached banner.
        #expect(
            AppStateBridge.sessionConnectionPresentation(
                hasHostSnapshot: true,
                rawStatus: .offline,
                snapshot: cachedLoading
            ) == .hostOffline(cached: true)
        )

        // Failed live refresh over cached rows never claims 0 Agents or gets stuck connecting.
        let cachedFailed = makeSessionListSnapshot(
            displayState: .content,
            error: AppError(code: .unavailable, retryable: true),
            showingCached: true,
            agents: []
        )
        #expect(
            AppStateBridge.sessionConnectionPresentation(
                hasHostSnapshot: false,
                rawStatus: .connected,
                snapshot: cachedFailed
            ) == .healthy(agentCount: nil)
        )

        // Once live inventory arrives, report the real online Agent count.
        let liveReady = makeSessionListSnapshot(
            displayState: .content,
            showingCached: false,
            agents: [
                summary(agentId: "a1", name: "Codex", isOnline: true),
                summary(agentId: "a2", name: "DSH", isOnline: true),
            ]
        )
        #expect(
            AppStateBridge.sessionConnectionPresentation(
                hasHostSnapshot: true,
                rawStatus: .connected,
                snapshot: liveReady
            ) == .healthy(agentCount: 2)
        )
    }

    private func makeSessionListSnapshot(
        displayState: SessionListDisplayState,
        error: AppError? = nil,
        showingCached: Bool,
        agents: [SessionListAgentSummary]
    ) -> SessionListSnapshot {
        SessionListSnapshot(
            revision: 1,
            hostId: "host-1",
            displayState: displayState,
            error: error,
            rows: [],
            workspaces: [],
            agents: agents,
            isMultiAgent: agents.count > 1,
            agentFilter: nil,
            cwdFilter: nil,
            showingCached: showingCached,
            complete: !showingCached,
            hasMore: false,
            loadingMore: false,
            query: "",
            showsArchived: false,
            archivedCount: 0,
            emptyReason: nil,
            suggestedCreateCwd: "",
            createAgentId: nil,
            createCwd: nil,
            createCwdExplicitDefault: false,
            agentChips: [],
            projectSections: [],
            recentWorkspaces: [],
            connectionPresentation: .connecting
        )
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
