// Regressions for background suspension.
//
// The contract is bounded: when the `.background` transition is accepted the
// runtime requests a UIKit background task assertion before any await, runs the
// ordered log flush / draft persistence / Core watch pause / Host monitor stop
// inside it, and ends the assertion on completion or OS expiration. iOS grants
// only a bounded window (about 30 seconds); the 60-second Core dispatch bound
// can still outlive it, so expiration is logged and the process may suspend
// before a wedged call settles. These tests prove ordering within the
// assertion, not durability beyond the window.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Background persistence")
@MainActor
struct BackgroundPersistenceTests {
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

    @Test("pausing the conversation awaits the draft flush and the Core watch stop")
    func pauseAwaitsDraftAndWatchStop() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let hostId = "host-local"
        let sessionId = "session-idle"
        await bridge.openConversation(hostId: hostId, sessionId: sessionId, title: "Idle")
        #expect(bridge.conversation?.availability == .live)
        bridge.draftText = "unsent background draft"

        await bridge.pauseConversation()

        #expect(
            try bridge.readDraft(hostId: hostId, sessionId: sessionId) == "unsent background draft",
            "pausing must not return until the open draft is persisted"
        )
        #expect(
            bridge.conversation?.availability == .reconnecting,
            "pausing must not return until Core has stopped the watch"
        )

        bridge.draftText = ""
        await bridge.pauseConversation()
        #expect(
            try bridge.readDraft(hostId: hostId, sessionId: sessionId) == nil,
            "pausing with an empty composer must clear the persisted draft before returning"
        )
    }

    @Test("background transition completes only after the draft is persisted and the watch paused")
    func backgroundTransitionAwaitsDraftAndWatchStop() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(runtime.selectedHostId)
        let sessionId = try #require(runtime.conversation?.sessionId)
        let opened = await waitUntil {
            bridge.openHostId == hostId
                && bridge.openSessionId == sessionId
                && bridge.conversation?.availability == .live
        }
        #expect(opened)
        bridge.draftText = "background draft from runtime"

        await runtime.handleScenePhase(.background)

        #expect(
            try bridge.readDraft(hostId: hostId, sessionId: sessionId) == "background draft from runtime"
        )
        #expect(bridge.conversation?.availability == .reconnecting)

        let resume = runtime.scenePhaseDidChange(.active)
        #expect(runtime.scene.observationSuspended)
        await resume.value
        #expect(runtime.scene.isActiveAndResumed)
        let resumed = await waitUntil { bridge.conversation?.availability == .live }
        #expect(resumed, "the watch must reconnect from Core's retained cursor after the pause")
    }

    @Test("background assertion begins before awaiting work and ends after draft, pause and monitor stop")
    func backgroundAssertionOrdersWorkBeforeEnd() async throws {
        let provider = FakeBackgroundExecutionProvider()
        let (runtime, directory) = try makePatrolRuntime(backgroundExecution: provider)
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(runtime.selectedHostId)
        let sessionId = try #require(runtime.conversation?.sessionId)
        let ready = await waitUntil {
            bridge.openHostId == hostId
                && bridge.openSessionId == sessionId
                && bridge.conversation?.availability == .live
        }
        #expect(ready)

        bridge.draftText = "ordered background draft"
        var actions: [String] = []
        bridge.actionObserver = { action in
            switch action {
            case .stopHostMonitor: actions.append("stopHostMonitor")
            case .pauseConversation: actions.append("pauseConversation")
            default: break
            }
        }
        var draftAtEnd: String?
        var pausedAtEnd = false
        var monitorStopDispatchedAtEnd = false
        provider.onEnd = { _ in
            draftAtEnd = try? bridge.readDraft(hostId: hostId, sessionId: sessionId)
            pausedAtEnd = bridge.conversation?.availability == .reconnecting
            monitorStopDispatchedAtEnd = actions.contains("stopHostMonitor")
        }

        let transition = runtime.scenePhaseDidChange(.background)
        // On the main actor no awaited work can run before this synchronous
        // return: the assertion must already be requested, while the draft,
        // watch and Host monitor are still untouched.
        #expect(provider.beginCount == 1)
        #expect(provider.activeCount == 1)
        #expect(try bridge.readDraft(hostId: hostId, sessionId: sessionId) == nil)
        #expect(bridge.conversation?.availability == .live)

        await transition.value

        guard provider.events.count == 2 else {
            Issue.record("expected one begin and one end, got \(provider.events)")
            return
        }
        guard case let .began(name, begunID) = provider.events[0],
              case let .ended(endedID) = provider.events[1] else {
            Issue.record("expected begin then end, got \(provider.events)")
            return
        }
        #expect(!name.isEmpty)
        #expect(endedID == begunID)
        #expect(provider.activeCount == 0)
        #expect(provider.endCount == 1)
        #expect(provider.endAttempts == 1)
        #expect(draftAtEnd == "ordered background draft")
        #expect(pausedAtEnd, "the watch must be paused before the background assertion ends")
        #expect(
            monitorStopDispatchedAtEnd,
            "the Host-monitor stop must be dispatched before the background assertion ends"
        )
    }

    @Test("a background assertion ends even when a runtime replacement fences the transition")
    func backgroundAssertionEndsWhenFencedByReplacement() async throws {
        let provider = FakeBackgroundExecutionProvider()
        let (runtime, directory) = try makePatrolRuntime(backgroundExecution: provider)
        defer { try? FileManager.default.removeItem(at: directory) }
        provider.onBegin = { _ in
            // Simulate an instance switch landing between accepting the
            // background notification and the serialized transition running.
            runtime.activationGeneration &+= 1
        }

        let transition = runtime.scenePhaseDidChange(.background)
        #expect(provider.activeCount == 1)
        await transition.value

        #expect(provider.activeCount == 0)
        #expect(provider.endCount == 1)
        #expect(provider.endAttempts == 1)
    }

    @Test("OS expiration ends the assertion once and the ordered teardown still settles")
    func backgroundAssertionExpirationIsBoundedAndIdempotent() async throws {
        let provider = FakeBackgroundExecutionProvider()
        let logDirectory = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinBackgroundLog-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: logDirectory, withIntermediateDirectories: true)
        let log = AppLog(store: AppLogStore(directory: logDirectory), appVersion: "test")
        let (runtime, directory) = try makePatrolRuntime(backgroundExecution: provider, appLog: log)
        defer {
            log.close()
            try? FileManager.default.removeItem(at: directory)
            try? FileManager.default.removeItem(at: logDirectory)
        }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(runtime.selectedHostId)
        let sessionId = try #require(runtime.conversation?.sessionId)
        let ready = await waitUntil {
            bridge.openHostId == hostId
                && bridge.openSessionId == sessionId
                && bridge.conversation?.availability == .live
        }
        #expect(ready)
        bridge.draftText = "draft across expiration"

        let transition = runtime.scenePhaseDidChange(.background)
        let assertion = try #require(provider.activeAssertions.first)
        provider.expire(assertion)
        #expect(provider.activeCount == 0)
        #expect(provider.events.last == FakeBackgroundExecutionProvider.Event.expired(id: assertion.id))

        await transition.value

        #expect(
            try bridge.readDraft(hostId: hostId, sessionId: sessionId) == "draft across expiration",
            "the ordered teardown still settles after the assertion window expires"
        )
        #expect(bridge.conversation?.availability == .reconnecting)
        #expect(!bridge.isHostMonitorActive)
        #expect(
            provider.endCount == 0,
            "the completion path must not end an already-expired assertion a second time"
        )
        #expect(
            provider.endAttempts == 1,
            "the completion path must still attempt to end the assertion after OS expiration"
        )
        #expect(provider.events.count == 2)
        #expect(provider.events.last == FakeBackgroundExecutionProvider.Event.expired(id: assertion.id))

        log.flush()
        let text = try String(contentsOf: log.store.currentURL, encoding: .utf8)
        #expect(
            text.contains("scene.background.expired"),
            "an expired assertion must be observable in the redacted app log"
        )
    }

    @Test("inactive and active transitions do not request a background assertion")
    func inactiveDoesNotRequestBackgroundAssertion() async throws {
        let provider = FakeBackgroundExecutionProvider()
        let (runtime, directory) = try makePatrolRuntime(backgroundExecution: provider)
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.launchRestore()

        await runtime.handleScenePhase(.inactive)
        await runtime.handleScenePhase(.active)

        #expect(provider.beginCount == 0)
        #expect(provider.events.isEmpty)
    }

    @Test("a denied background assertion registers no window and is logged")
    func deniedBackgroundAssertionIsLogged() async throws {
        let provider = FakeBackgroundExecutionProvider()
        provider.grantsAssertions = false
        let logDirectory = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinBackgroundDeniedLog-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: logDirectory, withIntermediateDirectories: true)
        let log = AppLog(store: AppLogStore(directory: logDirectory), appVersion: "test")
        let (runtime, directory) = try makePatrolRuntime(backgroundExecution: provider, appLog: log)
        defer {
            log.close()
            try? FileManager.default.removeItem(at: directory)
            try? FileManager.default.removeItem(at: logDirectory)
        }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(runtime.selectedHostId)
        let sessionId = try #require(runtime.conversation?.sessionId)
        let ready = await waitUntil {
            bridge.openHostId == hostId
                && bridge.openSessionId == sessionId
                && bridge.conversation?.availability == .live
        }
        #expect(ready)
        bridge.draftText = "draft without an assertion window"

        let transition = runtime.scenePhaseDidChange(.background)

        // On the main actor the denial is observed synchronously: no assertion
        // window and no expiration handler may be registered.
        #expect(provider.deniedCount == 1)
        #expect(provider.beginCount == 0)
        #expect(provider.activeCount == 0)
        #expect(
            provider.events == [
                FakeBackgroundExecutionProvider.Event.denied(
                    name: "com.whalerein.ios.scene.background"
                )
            ]
        )
        await transition.value

        // No assertion existed, so the completion path must not try to end one.
        #expect(provider.endAttempts == 0)
        #expect(provider.endCount == 0)
        // The ordered suspension work still runs on a best-effort basis.
        #expect(
            try bridge.readDraft(hostId: hostId, sessionId: sessionId) == "draft without an assertion window",
            "a denied assertion must not skip the draft flush"
        )
        #expect(bridge.conversation?.availability == .reconnecting)
        #expect(!bridge.isHostMonitorActive)

        log.flush()
        let text = try String(contentsOf: log.store.currentURL, encoding: .utf8)
        #expect(
            text.contains("scene.background.denied"),
            "a denied assertion must be observable in the redacted app log"
        )
        #expect(
            !text.contains("scene.background.expired"),
            "a denied assertion has no expiration window to report"
        )
    }
}
