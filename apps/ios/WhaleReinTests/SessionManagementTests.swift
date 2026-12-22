// Tests for session management (grouped model catalog, details, create, fork)
// through AppStateBridge.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Session management bridge")
@MainActor
struct SessionManagementTests {
    private func scopedBridge() async throws -> (AppStateBridge, String, String) {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        let sessionId = try #require(bridge.sessionRows.first?.sessionId)
        return (bridge, hostId, sessionId)
    }

    @Test("ready scenario loads session details and the grouped model picker")
    func loadsCatalogAndDetails() async throws {
        let (bridge, hostId, sessionId) = try await scopedBridge()

        await bridge.loadSessionDetails(hostId: hostId, sessionId: sessionId)
        let inspection = try #require(bridge.inspection(for: hostId, sessionId: sessionId))
        #expect(inspection.detailsStatus == .ready)
        #expect(inspection.details?.sessionId == sessionId)

        await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId)
        let loaded = try #require(bridge.inspection(for: hostId, sessionId: sessionId))
        #expect(loaded.catalogStatus == .ready)
        #expect(loaded.catalog != nil)

        let picker = try #require(loaded.picker)
        #expect(picker.groups.count == 1)
        #expect(picker.groups.first?.name == "OpenAI")
        #expect(picker.groups.first?.models.count == 2)
        #expect(picker.groups.first?.models.first(where: { $0.isEffective })?.model == "gpt-5")
        #expect(picker.groups.first?.isEffective == true)
        #expect(picker.effective?.providerName == "OpenAI")
    }

    @Test("a failed provider expands grouped rows with a localized failure name")
    func failedProviderIsSurfaced() async throws {
        let (bridge, hostId, sessionId) = try await scopedBridge()
        await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId)

        let picker = try #require(
            bridge.sessionManagement?.picker
                ?? bridge.inspection(for: hostId, sessionId: sessionId)?.picker
        )
        #expect(picker.showGroups, "one failed provider must switch the picker to grouped rows")
        #expect(picker.failures.count == 1)
        #expect(picker.failures.first?.name == "Anthropic")
        #expect(picker.failures.first?.code == "unsupported_capability")
    }

    @Test("create support probe populates agents for the host")
    func loadsCreateSupport() async throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadCreateSupport(hostId: hostId)
        #expect(bridge.sessionManagement != nil)
        #expect(!(bridge.sessionManagement?.agents.isEmpty ?? true))
    }

    @Test("fork reads the Core-inserted child row from the session list")
    func forkReadsInsertedChildRow() async throws {
        let (bridge, hostId, sessionId) = try await scopedBridge()

        await bridge.forkSession(hostId: hostId, sessionId: sessionId)
        bridge.refresh(.sessionManagement)
        bridge.refresh(.sessionList)

        let fork = try #require(bridge.sessionManagement?.fork)
        #expect(fork.status == .confirmed)
        #expect(fork.childSessionId == "\(sessionId)-fork")
        let child = bridge.sessionRows.first { $0.sessionId == "\(sessionId)-fork" }
        #expect(child != nil, "Core must insert the forked child into the session list")
        #expect(child?.hostId == hostId)
    }

    @Test("offline cached session keeps the ready catalog picker and its models")
    func offlineCachedCatalogSurfacesPicker() async throws {
        let (bridge, hostId, sessionId) = try await scopedBridge()
        await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId)

        var management = try #require(bridge.sessionManagement)
        let cachedPicker = try #require(management.picker)
        #expect(management.catalogStatus == .ready)
        #expect(cachedPicker.groups.flatMap(\.models).map(\.model) == ["gpt-5", "gpt-5-mini"])

        // Swift cannot drive the real encrypted Core cache offline without a
        // live Host or a new Core fixture hook. Apply the cached/offline
        // projection Core publishes after `resolve_session_agent` hydrates the
        // persisted mapping and catalog: the Host is offline over cached rows,
        // the catalog/picker are Ready, and the passive session-model read
        // failed offline. Swift must keep rendering that cached picker rather
        // than replacing it with a loading or error placeholder.
        var shell = try #require(bridge.shell)
        shell.revision += 1
        shell.hosts = shell.hosts.map { host in
            var host = host
            if host.hostId == hostId {
                host.online = false
                host.connectionState = "offline"
                host.connectionCode = "host_offline"
            }
            return host
        }
        bridge.apply(.shell(shell))

        var cachedList = try #require(bridge.sessionList)
        cachedList.revision += 1
        cachedList.displayState = .content
        cachedList.showingCached = true
        bridge.apply(.sessionList(cachedList))

        management.revision += 1
        management.catalogError = nil
        management.picker = cachedPicker
        management.sessionModelStatus = .failed
        management.sessionModelError = AppError(code: .hostOffline, retryable: true)
        bridge.apply(.sessionManagement(management))

        #expect(
            AppStateBridge.sessionConnectionPresentation(
                hasHostSnapshot: true,
                rawStatus: .offline,
                snapshot: cachedList
            ) == .hostOffline(cached: true)
        )

        let options = ComposerOptionsView(
            bridge: bridge,
            hostId: hostId,
            sessionId: sessionId,
            source: .active
        )
        let picker = try #require(options.picker)
        #expect(options.isModelLoading == false)
        #expect(options.management?.catalogStatus == .ready)
        #expect(options.management?.catalogError == nil)
        #expect(picker == cachedPicker)
        #expect(picker.stale == false)
        #expect(picker.groups.flatMap(\.models).map(\.model) == ["gpt-5", "gpt-5-mini"])
        #expect(picker.effective?.provider == "openai")
        #expect(picker.effective?.model == "gpt-5")
    }
}
