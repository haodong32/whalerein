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

    @Test("cancelling a pending create suppresses late navigation")
    func cancelDuringCreateDoesNotNavigate() async throws {
        SessionCreateMemory.clearAll()
        defer { SessionCreateMemory.clearAll() }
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
        SessionCreateMemory.clearAll()
        defer { SessionCreateMemory.clearAll() }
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
        SessionCreateMemory.clearAll()
        defer { SessionCreateMemory.clearAll() }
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
        SessionCreateMemory.clearAll()
        defer { SessionCreateMemory.clearAll() }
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
        SessionCreateMemory.clearAll()
        defer { SessionCreateMemory.clearAll() }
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
        SessionCreateMemory.clearAll()
        defer { SessionCreateMemory.clearAll() }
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
        SessionCreateMemory.clearAll()
        defer { SessionCreateMemory.clearAll() }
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
}
