// Tests for the create-sheet flow across Core's session list filters.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Session create flow")
@MainActor
struct SessionCreateFlowTests {
    @MainActor
    private final class CreateGate {
        private var continuation: CheckedContinuation<String?, Never>?

        var isWaiting: Bool { continuation != nil }

        func wait() async -> String? {
            await withCheckedContinuation { continuation in
                self.continuation = continuation
            }
        }

        func release(sessionId: String) {
            continuation?.resume(returning: sessionId)
            continuation = nil
        }

        func releaseFailure() {
            continuation?.resume(returning: nil)
            continuation = nil
        }
    }

    private func waitUntil(
        _ condition: @MainActor () -> Bool,
        timeout: Duration = .seconds(2)
    ) async -> Bool {
        let deadline = ContinuousClock.now + timeout
        while ContinuousClock.now < deadline {
            if condition() { return true }
            try? await Task.sleep(for: .milliseconds(10))
        }
        return condition()
    }

    @Test("a confirmed create opens the new conversation while a search hides its row")
    func createOpensSessionHiddenBySearch() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        await bridge.loadCreateSupport(hostId: hostId)
        try await bridge.dispatch(.searchSessions(query: "Alpha"))
        #expect(bridge.sessionRows.map(\.sessionId) == ["session-a", "session-b"])
        // A prior confirmed create in /work/beta recorded Core's Host-scoped
        // preference; the next sheet restores that folder even though the
        // active "Alpha" search does not match it.
        let seeded = SessionCreateView(
            hostId: hostId,
            initialCwd: "/work/beta",
            bridge: bridge,
            openConversation: { _, _ in }
        )
        await seeded.submit()
        #expect(bridge.createCwd(for: hostId) == "/work/beta")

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

    @Test("cancelling a pending create suppresses late navigation")
    func cancelDuringCreateDoesNotNavigate() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        await bridge.loadCreateSupport(hostId: hostId)
        let gate = CreateGate()
        var opened: (hostId: String, sessionId: String)?
        var view = SessionCreateView(
            hostId: hostId,
            bridge: bridge,
            openConversation: { hostId, sessionId in
                opened = (hostId, sessionId)
            }
        )
        view.createOverride = { _, _ in await gate.wait() }
        let submittedView = view

        let task = Task { await submittedView.submit() }
        #expect(await waitUntil { gate.isWaiting })
        view.submission.cancel()
        gate.release(sessionId: "session-cancelled")
        await task.value

        #expect(opened == nil)
    }

    @Test("a cancelled create with a confirmed result reports it once as retained")
    func cancelDuringCreateReportsRetainedResult() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        await bridge.loadCreateSupport(hostId: hostId)
        let gate = CreateGate()
        var opened: (hostId: String, sessionId: String)?
        var retained: (hostId: String, sessionId: String)?
        var view = SessionCreateView(
            hostId: hostId,
            bridge: bridge,
            openConversation: { hostId, sessionId in
                opened = (hostId, sessionId)
            },
            onRetainedResult: { hostId, sessionId in
                retained = (hostId, sessionId)
            }
        )
        view.createOverride = { _, _ in await gate.wait() }
        let submittedView = view

        let task = Task { await submittedView.submit() }
        #expect(await waitUntil { gate.isWaiting })
        view.submission.cancel()
        gate.release(sessionId: "session-retained")
        await task.value

        #expect(opened == nil)
        #expect(retained?.hostId == hostId)
        #expect(retained?.sessionId == "session-retained")
    }

    @Test("a confirmed create does not emit an extra retained notice")
    func confirmedCreateDoesNotReportRetainedResult() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        await bridge.loadCreateSupport(hostId: hostId)
        var opened: (hostId: String, sessionId: String)?
        var retained: (hostId: String, sessionId: String)?
        let view = SessionCreateView(
            hostId: hostId,
            bridge: bridge,
            openConversation: { hostId, sessionId in
                opened = (hostId, sessionId)
            },
            onRetainedResult: { hostId, sessionId in
                retained = (hostId, sessionId)
            }
        )
        await view.submit()

        #expect(opened?.hostId == hostId)
        #expect(retained == nil)
    }

    @Test("cancelling a pending create suppresses a late failure alert")
    func cancelDuringCreateSuppressesLateFailure() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        await bridge.loadCreateSupport(hostId: hostId)
        let gate = CreateGate()
        var view = SessionCreateView(
            hostId: hostId,
            bridge: bridge,
            openConversation: { _, _ in }
        )
        view.createOverride = { _, _ in await gate.wait() }
        let submittedView = view

        let task = Task { await submittedView.submit() }
        #expect(await waitUntil { gate.isWaiting })
        view.submission.cancel()
        gate.releaseFailure()
        await task.value

        #expect(submittedView.errorKey == nil)
    }

    @Test("a cancelled create completion is dropped after an identity transition")
    func cancelledCreateDroppedAfterRevocation() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(runtime.selectedHostId ?? bridge.shell?.hosts.first?.hostId)
        await bridge.loadCreateSupport(hostId: hostId)

        let gate = CreateGate()
        var opened: (hostId: String, sessionId: String)?
        var retained: (hostId: String, sessionId: String)?
        let lifecycle = SessionCreateLifecycle(
            activationGeneration: runtime.activationGeneration,
            lifecycleEpoch: runtime.lifecycleEpoch
        )
        var view = SessionCreateView(
            hostId: hostId,
            bridge: bridge,
            openConversation: { hostId, sessionId in
                opened = (hostId, sessionId)
            },
            onRetainedResult: { hostId, sessionId in
                retained = (hostId, sessionId)
            },
            lifecycle: lifecycle,
            lifecycleIsCurrent: { started in
                runtime.activationGeneration == started.activationGeneration
                    && runtime.lifecycleEpoch == started.lifecycleEpoch
                    && runtime.isPaired
                    && !runtime.isAccessBlocked
                    && !runtime.isRevoked
            }
        )
        view.createOverride = { _, _ in await gate.wait() }
        let submittedView = view

        let task = Task { await submittedView.submit() }
        #expect(await waitUntil { gate.isWaiting })
        view.submission.cancel()
        runtime.enterRevoked()
        gate.release(sessionId: "session-retained")
        await task.value

        #expect(opened == nil)
        #expect(retained == nil)
        #expect(runtime.notice == nil)
        #expect(runtime.conversation == nil)
    }

    @Test("a confirmed create is dropped after a device reset")
    func confirmedCreateDroppedAfterDeviceReset() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(runtime.selectedHostId ?? bridge.shell?.hosts.first?.hostId)
        await bridge.loadCreateSupport(hostId: hostId)

        let gate = CreateGate()
        var opened: (hostId: String, sessionId: String)?
        var retained: (hostId: String, sessionId: String)?
        let lifecycle = SessionCreateLifecycle(
            activationGeneration: runtime.activationGeneration,
            lifecycleEpoch: runtime.lifecycleEpoch
        )
        var view = SessionCreateView(
            hostId: hostId,
            bridge: bridge,
            openConversation: { hostId, sessionId in
                opened = (hostId, sessionId)
            },
            onRetainedResult: { hostId, sessionId in
                retained = (hostId, sessionId)
            },
            lifecycle: lifecycle,
            lifecycleIsCurrent: { started in
                runtime.activationGeneration == started.activationGeneration
                    && runtime.lifecycleEpoch == started.lifecycleEpoch
                    && runtime.isPaired
                    && !runtime.isAccessBlocked
                    && !runtime.isRevoked
            }
        )
        view.createOverride = { _, _ in await gate.wait() }
        let submittedView = view

        let task = Task { await submittedView.submit() }
        #expect(await waitUntil { gate.isWaiting })
        runtime.deviceDidReset()
        gate.release(sessionId: "session-reset")
        await task.value

        #expect(opened == nil)
        #expect(retained == nil)
        #expect(runtime.notice == nil)
        #expect(runtime.conversation == nil)
    }

    @Test("a confirmed create is dropped after an activation replacement")
    func confirmedCreateDroppedAfterActivationReplacement() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(runtime.selectedHostId ?? bridge.shell?.hosts.first?.hostId)
        await bridge.loadCreateSupport(hostId: hostId)

        let gate = CreateGate()
        var opened: (hostId: String, sessionId: String)?
        var retained: (hostId: String, sessionId: String)?
        let lifecycle = SessionCreateLifecycle(
            activationGeneration: runtime.activationGeneration,
            lifecycleEpoch: runtime.lifecycleEpoch
        )
        var view = SessionCreateView(
            hostId: hostId,
            bridge: bridge,
            openConversation: { hostId, sessionId in
                opened = (hostId, sessionId)
            },
            onRetainedResult: { hostId, sessionId in
                retained = (hostId, sessionId)
            },
            lifecycle: lifecycle,
            lifecycleIsCurrent: { started in
                runtime.activationGeneration == started.activationGeneration
                    && runtime.lifecycleEpoch == started.lifecycleEpoch
                    && runtime.isPaired
                    && !runtime.isAccessBlocked
                    && !runtime.isRevoked
            }
        )
        view.createOverride = { _, _ in await gate.wait() }
        let submittedView = view

        let task = Task { await submittedView.submit() }
        #expect(await waitUntil { gate.isWaiting })
        #expect(await runtime.switchInstance(id: "cloud-production") == nil)
        gate.release(sessionId: "session-replaced")
        await task.value

        #expect(opened == nil)
        #expect(retained == nil)
        #expect(runtime.notice == nil)
    }

    // MARK: - Create support recovery (BUG-009)

    /// Publish the exact `SessionManagementSnapshot` shape Core commits when
    /// `LoadSessionCreateAgents` fails (`fail_create_agents`) or answers with
    /// no create-capable Agents (`apply_create_agents(empty)`). The scenario
    /// backend always answers create-agent reads, so the already-published
    /// failure/empty projection is injected at Core's live revision through
    /// the bridge's existing projection seam; Core's next commit advances past
    /// it, so a real retry reaches `begin_agents` and publishes fresh Agents.
    private func injectCreateSupportUnavailable(
        _ bridge: AppStateBridge,
        hostId: String,
        failed: Bool
    ) throws {
        let current = try #require(bridge.sessionManagement)
        var snapshot = current
        snapshot.agents = []
        snapshot.agentsHostId = hostId
        snapshot.agentsStatus = failed ? .failed : .ready
        let error: AppError? = failed ? AppError(code: .hostOffline, retryable: true) : nil
        snapshot.agentsError = error
        snapshot.createSupported = false
        snapshot.createSupportedKnown = true
        snapshot.createSupportedError = error
        snapshot.canCreate = false
        bridge.apply(.sessionManagement(snapshot))
    }

    private func createSupportLoadCounter(_ bridge: AppStateBridge) -> () -> Int {
        var loads = 0
        bridge.actionObserver = { action in
            if case .loadSessionCreateAgents = action { loads += 1 }
        }
        return { loads }
    }

    @Test("a failed create-support probe is retried and restores create")
    func failedCreateSupportProbeRecoversOnReload() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        try injectCreateSupportUnavailable(bridge, hostId: hostId, failed: true)

        #expect(bridge.createSupportKnown(hostId: hostId), "Core marks a failed probe as known")
        #expect(!bridge.canCreateSession(hostId: hostId))
        #expect(bridge.agents(for: hostId).isEmpty)
        // The list itself is healthy and shows the Host's online Agent, so the
        // create-support read is the only stale half of the projection.
        let catalogHasOnlineAgent = bridge.sessionAgents(forHost: hostId).contains(where: \.isOnline)
        #expect(catalogHasOnlineAgent)
        let loads = createSupportLoadCounter(bridge)

        await SessionCreatePresentation.loadCreateSupport(bridge: bridge, hostId: hostId)

        #expect(loads() == 1, "a failed create-support probe must be re-read instead of trusted forever")
        #expect(bridge.canCreateSession(hostId: hostId))
        #expect(bridge.agents(for: hostId).map(\.agentId) == ["agent-1"])
        #expect(bridge.sessionManagement?.agentsStatus == .ready)
        #expect(bridge.sessionManagement?.createSupportedError == nil)
    }

    @Test("an empty create-agent probe is reconciled once the catalog exposes an online Agent")
    func emptyCreateSupportProbeRecoversWhenAgentAvailable() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        // Zero Agents at first probe, then an Agent becomes available on the
        // Host and the session list's catalog carries it.
        try injectCreateSupportUnavailable(bridge, hostId: hostId, failed: false)

        #expect(bridge.createSupportKnown(hostId: hostId))
        #expect(!bridge.canCreateSession(hostId: hostId))
        let catalogHasOnlineAgent = bridge.sessionAgents(forHost: hostId).contains(where: \.isOnline)
        #expect(catalogHasOnlineAgent)
        let loads = createSupportLoadCounter(bridge)

        await SessionCreatePresentation.loadCreateSupport(bridge: bridge, hostId: hostId)

        #expect(loads() == 1)
        #expect(bridge.canCreateSession(hostId: hostId))
        #expect(bridge.sessionManagement?.createSupported == true)
    }

    @Test("opening the create sheet retries a failed create-support probe")
    func createSheetLoadRetriesFailedSupport() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        try injectCreateSupportUnavailable(bridge, hostId: hostId, failed: true)
        let loads = createSupportLoadCounter(bridge)
        let view = SessionCreateView(
            hostId: hostId,
            bridge: bridge,
            openConversation: { _, _ in }
        )

        await view.loadSupportIfNeeded()

        #expect(loads() == 1)
        #expect(bridge.canCreateSession(hostId: hostId))
        #expect(view.effectiveAgentId == "agent-1")
    }

    @Test("a confirmed create projection is not re-probed on every refresh")
    func confirmedCreateSupportIsNotReloaded() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        await bridge.loadCreateSupport(hostId: hostId)
        #expect(bridge.canCreateSession(hostId: hostId))
        let loads = createSupportLoadCounter(bridge)

        await SessionCreatePresentation.loadCreateSupport(bridge: bridge, hostId: hostId)

        #expect(loads() == 0, "a healthy create projection must not issue an extra Host read")
        #expect(bridge.canCreateSession(hostId: hostId))
    }
}
