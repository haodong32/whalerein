// Network-path reconciliation: overlapping callbacks collapse to the newest
// intent, a stale reconnect cannot overwrite a newer path, and path changes
// received while inactive or during a foreground resume are replayed once
// observation is active again.

import Foundation
import Testing
@testable import WhaleRein

@MainActor
private final class LifecycleGate {
    private var continuation: CheckedContinuation<Void, Never>?
    private var isReleased = false

    var isWaiting: Bool { continuation != nil }

    func wait() async {
        if isReleased { return }
        await withCheckedContinuation { continuation in
            self.continuation = continuation
        }
    }

    func release() {
        isReleased = true
        continuation?.resume()
        continuation = nil
    }
}

@Suite("Network path reconciliation")
@MainActor
struct NetworkPathTests {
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

    private func makeReadyRuntime() async throws -> (AppRuntime, AppStateBridge, URL) {
        let (runtime, directory) = try makePatrolRuntime()
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(runtime.selectedHostId ?? bridge.shell?.hosts.first?.hostId)
        runtime.openConversation(hostId: hostId, sessionId: "session-a", title: "")
        let ready = await waitUntil {
            bridge.openSessionId == "session-a"
                && bridge.conversation?.availability == .live
        }
        #expect(ready)
        return (runtime, bridge, directory)
    }

    @Test("overlapping path changes collapse to the newest intent and a later change reconnects")
    func overlappingPathChangesCommitNewestSignature() async throws {
        let (runtime, _, directory) = try await makeReadyRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        await runtime.handleNetworkPathChange(isSatisfied: true, interfaceSignature: "wifi")
        #expect(runtime.lastNetworkPathSignature == "wifi")
        #expect(runtime.pendingNetworkPathSignature == nil)

        // Gate the reconnect triggered by cellular, then deliver wifi while the
        // reconnect is still awaiting the probe.
        let firstGate = LifecycleGate()
        runtime.networkPathReconnectProbe = { await firstGate.wait() }

        let cellular = Task {
            await runtime.handleNetworkPathChange(
                isSatisfied: true,
                interfaceSignature: "cellular"
            )
        }
        #expect(await waitUntil { firstGate.isWaiting })

        let wifi = Task {
            await runtime.handleNetworkPathChange(
                isSatisfied: true,
                interfaceSignature: "wifi"
            )
        }
        #expect(await waitUntil { runtime.pendingNetworkPathSignature == "wifi" })

        firstGate.release()
        await cellular.value
        await wifi.value

        #expect(
            runtime.lastNetworkPathSignature == "wifi",
            "the late cellular completion must not overwrite the newer wifi intent"
        )
        #expect(runtime.pendingNetworkPathSignature == nil)

        // A real subsequent cellular event must reconnect again rather than
        // being suppressed by a stale committed signature.
        let secondGate = LifecycleGate()
        runtime.networkPathReconnectProbe = { await secondGate.wait() }
        let nextCellular = Task {
            await runtime.handleNetworkPathChange(
                isSatisfied: true,
                interfaceSignature: "cellular"
            )
        }
        #expect(await waitUntil { secondGate.isWaiting })
        secondGate.release()
        await nextCellular.value

        #expect(runtime.lastNetworkPathSignature == "cellular")
        #expect(runtime.pendingNetworkPathSignature == nil)
    }

    @Test("a path change while inactive is replayed when the scene becomes active")
    func inactivePathChangeReplaysOnActive() async throws {
        let (runtime, _, directory) = try await makeReadyRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        await runtime.handleNetworkPathChange(isSatisfied: true, interfaceSignature: "wifi")
        #expect(runtime.lastNetworkPathSignature == "wifi")

        let gate = LifecycleGate()
        runtime.networkPathReconnectProbe = { await gate.wait() }

        await runtime.handleScenePhase(.inactive)
        await runtime.handleNetworkPathChange(
            isSatisfied: true,
            interfaceSignature: "cellular"
        )
        #expect(
            runtime.lastNetworkPathSignature == "wifi",
            "an inactive path change must stay pending instead of being consumed"
        )
        #expect(runtime.pendingNetworkPathSignature == "cellular")

        let active = Task { await runtime.handleScenePhase(.active) }
        #expect(await waitUntil { gate.isWaiting })
        gate.release()
        await active.value

        #expect(runtime.lastNetworkPathSignature == "cellular")
        #expect(runtime.pendingNetworkPathSignature == nil)
    }

    @Test("a path change during a foreground resume is replayed after the resume")
    func pathChangeDuringForegroundResumeReplays() async throws {
        let (runtime, bridge, directory) = try await makeReadyRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        await runtime.handleNetworkPathChange(isSatisfied: true, interfaceSignature: "wifi")
        #expect(runtime.lastNetworkPathSignature == "wifi")
        await runtime.handleScenePhase(.background)

        // Hold the resume reconnect behind a lifecycle blocker.
        let resumeGate = LifecycleGate()
        let resumeBlocker = Task { await resumeGate.wait() }
        bridge.conversationLifecycleTask = resumeBlocker
        #expect(await waitUntil { resumeGate.isWaiting })

        // The deferred path reconnect runs through the path worker probe.
        let deferredGate = LifecycleGate()
        runtime.networkPathReconnectProbe = { await deferredGate.wait() }
        let active = Task { await runtime.handleScenePhase(.active) }
        #expect(await waitUntil {
            runtime.scene.phase == .active && runtime.scene.observationSuspended
        })

        // The resume reconnect is still awaiting `blocker`, so the scene is
        // active but observation is not resumed yet.
        await runtime.handleNetworkPathChange(
            isSatisfied: true,
            interfaceSignature: "cellular"
        )
        #expect(runtime.pendingNetworkPathSignature == "cellular")
        #expect(runtime.lastNetworkPathSignature == "wifi")

        resumeGate.release()
        #expect(await waitUntil { deferredGate.isWaiting })
        #expect(runtime.lastNetworkPathSignature == "wifi")
        deferredGate.release()
        await active.value

        #expect(runtime.lastNetworkPathSignature == "cellular")
        #expect(runtime.pendingNetworkPathSignature == nil)
    }
}
