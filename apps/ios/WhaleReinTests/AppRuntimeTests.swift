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
            bridgeFactory: { _ in try AppStateBridge.scenario(scenarioId) }
        )
        let runtime = AppRuntime(
            environment: env,
            bridge: bridge
        )
        return (runtime, dir)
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
