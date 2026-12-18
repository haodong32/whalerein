// Unit tests for the thin AppRuntime shell over AppStateBridge.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("AppRuntime thin shell")
@MainActor
struct AppRuntimeTests {
    private func makeRuntime(scenarioId: String = "sessions.multi-workspace") throws -> (AppRuntime, URL) {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinRuntimeTest-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let config = AppComposition.makeFixtureConfigurationStore(dataDirectory: dir)
        let bridge = try AppStateBridge.scenario(scenarioId)
        bridge.dataDirectory = dir
        let env = AppEnvironment(
            appVersion: "0.1.0-test",
            dataDirectory: dir,
            scenario: .normal,
            clock: SystemClock(),
            uuid: UUID.init,
            configuration: config,
            activeInstance: config.activeInstance,
            usesFixtures: true,
            bridgeFactory: { _ in try AppStateBridge.scenario(scenarioId) },
            backgroundExecution: FakeBackgroundExecutionProvider()
        )
        let runtime = AppRuntime(
            environment: env,
            bridge: bridge
        )
        return (runtime, dir)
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

    @Test("launchRestore adopts paired hosts from Core and opens the first session")
    func launchRestoreOpensSession() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        #expect(runtime.isPaired)
        #expect(runtime.rootState == .ready)
        #expect(runtime.conversation != nil)
        #expect(runtime.selectedHostId != nil)
    }

    @Test("scene transitions toggle privacy shield immediately")
    func scenePhaseTogglesPrivacyShield() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.handleScenePhase(.inactive)
        #expect(runtime.isPrivacyShieldVisible)

        await runtime.handleScenePhase(.background)
        #expect(runtime.isPrivacyShieldVisible)

        await runtime.handleScenePhase(.active)
        #expect(!runtime.isPrivacyShieldVisible)
    }

    @Test("a foreground return after background keeps the privacy shield up until the resume reconciles")
    func foregroundReturnKeepsShieldUntilResume() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        #expect(runtime.conversation != nil)

        await runtime.handleScenePhase(.background)
        #expect(runtime.isPrivacyShieldVisible)

        let resume = runtime.scenePhaseDidChange(.active)
        #expect(
            runtime.isPrivacyShieldVisible,
            "Returning from a real background entry must keep the shield up until Core's watch has reconnected and the view is reconciled"
        )

        await resume.value
        #expect(!runtime.isPrivacyShieldVisible)
    }

    @Test("a brief inactive notification between background and active keeps the shield until resume")
    func briefInactiveKeepsBackgroundResumeShield() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        #expect(runtime.conversation != nil)

        await runtime.handleScenePhase(.background)
        await runtime.handleScenePhase(.inactive)
        #expect(runtime.isPrivacyShieldVisible)

        let resume = runtime.scenePhaseDidChange(.active)
        #expect(
            runtime.isPrivacyShieldVisible,
            "A brief inactive notification must not erase the pending background resume"
        )

        await resume.value
        #expect(!runtime.isPrivacyShieldVisible)
    }

    @Test("duplicate active notifications share one resume and reveal only after it finishes")
    func duplicateActiveNotificationsShareOneResume() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        await runtime.handleScenePhase(.background)

        let first = runtime.scenePhaseDidChange(.active)
        let duplicate = runtime.scenePhaseDidChange(.active)
        #expect(runtime.isPrivacyShieldVisible)

        await first.value
        await duplicate.value
        #expect(!runtime.isPrivacyShieldVisible)
    }

    @Test("setReasoningVisible persists through AppConfigurationStore")
    func reasoningVisibilityPersists() throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }

        #expect(!runtime.reasoningVisible)
        let error = runtime.setReasoningVisible(true)
        #expect(error == nil)
        #expect(runtime.reasoningVisible)
        #expect(runtime.environment.configuration?.reasoningVisible == true)
    }

    @Test("a failed reasoning preference write restores the previous toggle state")
    func failedReasoningWriteRollsBack() throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinRuntimeTest-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let document = dir.appendingPathComponent("client/app.toml")
        let binding = StubAppConfigurationBinding(configuration: .fixture(documentURL: document))
        let store = try AppConfigurationStore(documentPath: document.path, binding: binding)
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        bridge.dataDirectory = dir
        let env = AppEnvironment(
            appVersion: "0.1.0-test",
            dataDirectory: dir,
            scenario: .normal,
            clock: SystemClock(),
            uuid: UUID.init,
            configuration: store,
            activeInstance: store.activeInstance,
            usesFixtures: true,
            bridgeFactory: { _ in try AppStateBridge.scenario("sessions.multi-workspace") }
        )
        let runtime = AppRuntime(environment: env, bridge: bridge)
        #expect(!runtime.reasoningVisible)

        binding.reasoningError = SessionServiceError(.configuration)
        let code = runtime.setReasoningVisible(true)

        #expect(code == .configuration)
        #expect(
            !runtime.reasoningVisible,
            "A failed preference write must not leave the Settings toggle showing the unpersisted value"
        )
        #expect(runtime.environment.configuration?.reasoningVisible == false)
    }

    @Test("setDefaultRunningDelivery persists through AppConfigurationStore")
    func runningDeliveryPersists() throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }

        #expect(runtime.defaultRunningDelivery == .queue)
        let error = runtime.setDefaultRunningDelivery(.steer)
        #expect(error == nil)
        #expect(runtime.defaultRunningDelivery == .steer)
        #expect(runtime.environment.configuration?.defaultRunningDelivery == .steer)
    }

    @Test("deviceDidReset clears conversation and pairing state")
    func deviceResetClearsShell() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        #expect(runtime.conversation != nil)

        runtime.deviceDidReset()
        #expect(!runtime.isPaired)
        #expect(runtime.conversation == nil)
        #expect(runtime.prefersInvitationAfterDeviceReset)
    }

    @Test("inactive to active transition does not reload conversation or clear expanded blocks")
    func inactiveToActivePreservesConversationUIState() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        bridge.toggleBlockExpansion("block-1")
        #expect(bridge.expandedBlockIds.contains("block-1"))

        await runtime.handleScenePhase(.inactive)
        await runtime.handleScenePhase(.active)
        #expect(
            bridge.expandedBlockIds.contains("block-1"),
            "returning from .inactive (e.g. Control Center) must not reload conversation and wipe expanded blocks"
        )
    }

    @Test("a network path change while backgrounded does not reconnect the paused watch")
    func backgroundPathChangeDoesNotResumePausedWatch() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(runtime.selectedHostId)
        let sessionId = try #require(runtime.conversation?.sessionId)
        let ready = await waitUntil {
            bridge.openHostId == hostId
                && bridge.openSessionId == sessionId
                && bridge.conversation?.availability == .live
                && bridge.isHostMonitorActive
        }
        #expect(ready)

        await runtime.handleScenePhase(.background)
        #expect(bridge.conversation?.availability == .reconnecting)
        #expect(!bridge.isHostMonitorActive)

        // Seed the last-seen path, then cross a real interface transition.
        await runtime.handleNetworkPathChange(isSatisfied: true, interfaceSignature: "wifi")
        await runtime.handleNetworkPathChange(isSatisfied: true, interfaceSignature: "cellular")

        #expect(
            bridge.conversation?.availability == .reconnecting,
            "a backgrounded scene must stay suspended; only the ordered foreground resume may reconnect the watch"
        )
        #expect(
            !bridge.isHostMonitorActive,
            "a backgrounded scene must not restart the Host probe on a path change"
        )
    }

    @Test("only an active, resumed, paired and unrevoked scene reconnects on a path change")
    func pathChangeReconnectsOnlyWhenAuthorized() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let ready = await waitUntil { bridge.conversation?.availability == .live }
        #expect(ready)

        // Pause the watch through the bridge so reconnection is the only way
        // back to `.live`; that makes the guard observable.
        await bridge.pauseConversation()
        #expect(bridge.conversation?.availability == .reconnecting)
        await runtime.handleNetworkPathChange(isSatisfied: true, interfaceSignature: "wifi")

        runtime.isRevoked = true
        await runtime.handleNetworkPathChange(isSatisfied: true, interfaceSignature: "cellular")
        #expect(
            bridge.conversation?.availability == .reconnecting,
            "a revoked shell must not reconnect"
        )

        runtime.isRevoked = false
        runtime.isPaired = false
        await runtime.handleNetworkPathChange(isSatisfied: true, interfaceSignature: "wifi-2")
        #expect(
            bridge.conversation?.availability == .reconnecting,
            "an unpaired shell must not reconnect"
        )

        runtime.isPaired = true
        await runtime.handleNetworkPathChange(isSatisfied: true, interfaceSignature: "cellular-2")
        let reconnected = await waitUntil { bridge.conversation?.availability == .live }
        #expect(
            reconnected,
            "an active, resumed, paired and unrevoked shell must reconnect on a path change"
        )
    }

    @Test("cloudDidSignOut clears pairing without forcing self-hosted invitation screen")
    func cloudSignOutKeepsCloudSignInRoot() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        #expect(runtime.isPaired)

        runtime.cloudDidSignOut()
        #expect(!runtime.isPaired)
        #expect(runtime.conversation == nil)
        #expect(!runtime.prefersInvitationAfterDeviceReset)
    }
}
