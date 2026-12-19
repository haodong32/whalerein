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

    @Test("a confirmed create is inserted into Core's session list")
    func createdSessionAppearsInCoreList() async throws {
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
        bridge.refresh(.sessionList)
        let row = try #require(
            bridge.sessionRows.first { $0.hostId == hostId && $0.sessionId == sessionId }
        )

        #expect(row.hostId == hostId)
        #expect(row.sessionId == sessionId)
        #expect(row.agentName != nil)
        #expect(row.workspaceName == "alpha")
    }

    @Test("unknown scenario id throws unknownScenario")
    func unknownScenarioThrows() {
        #expect(throws: FfiError.self) {
            _ = try AppStateBridge.scenario("does-not-exist")
        }
    }

    @Test("create support, agents and folders never come from another Host")
    func createProjectionIsHostScoped() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        let session = try #require(bridge.sessionRows.first)
        await bridge.openConversation(
            hostId: hostId,
            sessionId: session.sessionId,
            title: session.title
        )
        await bridge.loadCreateSupport(hostId: hostId)
        #expect(bridge.canCreateSession(hostId: hostId))
        #expect(bridge.createSupportKnown(hostId: hostId))
        #expect(!SessionCreateView.onlineAgentIds(bridge: bridge, hostId: hostId).isEmpty)

        await bridge.loadCreateSupport(hostId: "host-other")

        #expect(!bridge.canCreateSession(hostId: hostId))
        #expect(!bridge.createSupportKnown(hostId: hostId))
        #expect(bridge.agents(for: hostId).isEmpty)
        #expect(SessionCreateView.onlineAgentIds(bridge: bridge, hostId: "host-other").isEmpty)
        #expect(bridge.recentWorkspaces(for: "host-other", prioritizing: nil).isEmpty)
        #expect(bridge.suggestedCreateCwd(for: "host-other") == "/")
    }

    @Test("inspecting another session leaves the open conversation scope intact")
    func detailsDoNotMoveOpenConversationManagement() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        let open = try #require(bridge.sessionRows.first)
        let inspected = try #require(bridge.sessionRows.dropFirst().first)
        await bridge.openConversation(
            hostId: hostId,
            sessionId: open.sessionId,
            title: open.title
        )
        // Load the active session's own management projection first, so
        // "unchanged" below is meaningful: a regression that writes the
        // inspected catalog/model into the active scope changes these values.
        await bridge.loadSessionDetails(hostId: hostId, sessionId: open.sessionId)
        await bridge.loadSessionModel(hostId: hostId, sessionId: open.sessionId)
        let active = try #require(bridge.sessionManagement)
        let picker = try #require(active.picker, "the active session must have a model picker")
        let catalog = try #require(active.catalog, "the active session must have a catalog")
        let effectiveModel = active.effectiveModel
        let selection = active.selection

        await bridge.loadSessionDetails(hostId: hostId, sessionId: inspected.sessionId)
        await bridge.loadSessionModel(hostId: hostId, sessionId: inspected.sessionId)

        let after = try #require(bridge.sessionManagement)
        #expect(after.hostId == hostId)
        #expect(after.session?.sessionId == open.sessionId)
        #expect(
            after.picker == picker,
            "inspecting another session must not rewrite the active picker"
        )
        #expect(
            after.effectiveModel == effectiveModel,
            "inspecting another session must not rewrite the active model badge"
        )
        #expect(
            after.catalog == catalog,
            "inspecting another session must not rewrite the active catalog"
        )
        #expect(
            after.selection == selection,
            "inspecting another session must not rewrite the active selection"
        )
        let inspection = try #require(
            bridge.inspection(for: hostId, sessionId: inspected.sessionId)
        )
        #expect(inspection.session.sessionId == inspected.sessionId)
        #expect(inspection.details?.sessionId == inspected.sessionId)
        #expect(inspection.catalog != nil)
        #expect(inspection.picker != nil)
    }

    @Test("a late details load cannot move the active scope or its model picker")
    func immediateDetailsDismissKeepsActiveSession() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        let open = try #require(bridge.sessionRows.first)
        let inspected = try #require(bridge.sessionRows.dropFirst().first)
        await bridge.openConversation(
            hostId: hostId,
            sessionId: open.sessionId,
            title: open.title
        )
        await bridge.loadSessionDetails(hostId: hostId, sessionId: open.sessionId)
        await bridge.loadSessionModel(hostId: hostId, sessionId: open.sessionId)
        let active = try #require(bridge.sessionManagement)
        let picker = try #require(active.picker)
        let catalog = try #require(active.catalog)
        let effectiveModel = active.effectiveModel
        let selection = active.selection

        let details = Task {
            await bridge.loadSessionDetails(hostId: hostId, sessionId: inspected.sessionId)
            await bridge.loadSessionModel(hostId: hostId, sessionId: inspected.sessionId)
        }
        await Task.yield()
        details.cancel()
        // Awaiting the cancelled task is the ordering barrier: the load has
        // settled either by applying its projection or by never starting.
        await details.value

        let after = try #require(bridge.sessionManagement)
        #expect(after.hostId == hostId)
        #expect(after.session?.sessionId == open.sessionId)
        // The active scope keeps exactly its own projection; nothing from the
        // inspected session leaks into the open conversation's management.
        #expect(after.picker == picker, "the active picker moved after a late inspection load")
        #expect(after.catalog == catalog, "the active catalog moved after a late inspection load")
        #expect(after.selection == selection, "the active selection moved after a late inspection load")
        #expect(
            after.effectiveModel == effectiveModel,
            "the active model badge moved after a late inspection load"
        )
        // Settled contract for the inspected projection: either the cancelled
        // load never applied (absent) or it settled completely — never a
        // partial slot that could shadow the active picker.
        if let inspection = bridge.inspection(for: hostId, sessionId: inspected.sessionId) {
            #expect(
                inspection.detailsStatus == .ready,
                "a settled inspection slot must be complete"
            )
            #expect(inspection.details?.sessionId == inspected.sessionId)
        }
    }

    @Test("a failed create surfaces Core's error instead of a generic internal failure")
    func failedCreateSurfacesCoreError() throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        var management = try #require(bridge.sessionManagement)
        management.create.status = .failed
        management.create.sessionId = nil
        management.create.error = AppError(code: .conflict, retryable: false)

        #expect(AppStateBridge.createFailureCode(from: management) == .conflict)

        management.create.error = nil
        management.create.status = .uncertain
        #expect(AppStateBridge.createFailureCode(from: management) == .unknownResult)
    }
}
