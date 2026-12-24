// Regressions for foreground resumes that are queued while the runtime is
// replaced (instance switch, configuration retry or fixture application).

import Foundation
import Testing
@testable import WhaleRein

@Suite("Scene runtime replacement")
@MainActor
struct SceneRuntimeReplacementTests {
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

    @Test("a queued foreground resume resolves after an instance switch replaces the runtime")
    func queuedResumeResolvesAfterInstanceSwitch() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        await runtime.launchRestore()
        await runtime.handleScenePhase(.background)
        #expect(runtime.scene.observationSuspended)

        // The OS delivers foreground while the instance switch is about to
        // replace the runtime generation. The resume is queued for the old one.
        let resume = runtime.scenePhaseDidChange(.active)
        let code = await runtime.switchInstance(id: "cloud-production")
        await resume.value

        #expect(code == nil)
        #expect(
            runtime.scene.isActiveAndResumed,
            "a skipped resume caused by runtime replacement must not leave observation suspended"
        )
    }

    @Test("background then instance switch then foreground reconciles the suspension")
    func backgroundInstanceSwitchThenActiveResumesObservation() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        await runtime.launchRestore()
        await runtime.handleScenePhase(.background)
        let code = await runtime.switchInstance(id: "cloud-production")
        await runtime.handleScenePhase(.active)

        #expect(code == nil)
        #expect(runtime.scene.isActiveAndResumed)
    }

    @Test("a runtime replaced while backgrounded does not start its watch before the active resume")
    func backgroundReplacementDefersWatchUntilActive() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        await runtime.launchRestore()
        await runtime.handleScenePhase(.background)
        let code = await runtime.switchInstance(id: "standalone")

        #expect(code == nil)
        let bridge = try #require(runtime.bridge)
        #expect(runtime.scene.observationSuspended)
        #expect(runtime.conversation != nil)

        // The replaced runtime's launch restore must not start a watch while
        // the app is still suspended; the ordered foreground resume owns it.
        let openedWhileBackgrounded = await waitUntil { !bridge.openSessionId.isEmpty }
        #expect(
            !openedWhileBackgrounded,
            "a runtime replaced while backgrounded must not start its watch before the next active resume"
        )

        await runtime.handleScenePhase(.active)

        let sessionId = try #require(runtime.conversation?.sessionId)
        let opened = await waitUntil {
            bridge.openSessionId == sessionId
                && bridge.conversation?.availability == .live
        }
        #expect(opened, "the foreground resume must open the deferred conversation exactly once")
        #expect(runtime.scene.isActiveAndResumed)
    }

    #if DEBUG
    @Test("a queued foreground resume resolves after a fixture runtime replacement")
    func queuedResumeResolvesAfterScenarioApply() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        await runtime.launchRestore()
        await runtime.handleScenePhase(.background)

        // Apply a real Core scenario: `Scenario.normal` names the live runtime
        // rather than a built-in scenario id, and a fixture switch must fail
        // explicitly when Core has no such scenario (no silent fallback).
        let scenario = try #require(ScenarioCatalog.all.first { $0.id == "sessions.multi-workspace" })
        let resume = runtime.scenePhaseDidChange(.active)
        let applied = await runtime.apply(scenario)
        await resume.value

        #expect(applied)
        #expect(runtime.scene.isActiveAndResumed)
    }
    #endif
}
