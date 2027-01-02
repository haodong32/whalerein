// Unit tests for the thin AppRuntime shell over AppStateBridge.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@MainActor
private final class ForgetGate {
    private var continuation: CheckedContinuation<Void, Never>?

    var isWaiting: Bool { continuation != nil }

    func wait() async {
        await withCheckedContinuation { continuation in
            self.continuation = continuation
        }
    }

    func release() {
        continuation?.resume()
        continuation = nil
    }
}

@Suite("AppRuntime thin shell")
@MainActor
struct AppRuntimeTests {
    private func makeRuntime(scenarioId: String = "sessions.multi-workspace") throws -> (AppRuntime, URL) {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinRuntimeTest-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let config = AppComposition.makeFixtureConfigurationStore(dataDirectory: dir)
        let bridge = try AppStateBridge.scenario(scenarioId)
        bridge.shellInstanceDirectory = dir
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

    private let pairingInvitation =
        "whalerein://pair?v=1&access=https%3A%2F%2Fstudio-mac.access.whalerein.test&token=fixturetoken1234&host=studio-mac"
    private let queuedPairingInvitation =
        "whalerein://pair?v=1&access=https%3A%2F%2Fstudio-other.access.whalerein.test&token=fixturetoken5678&host=studio-other"

    /// Open the container over the runtime's active Standalone scenario bridge.
    private func openPairingFlow(_ runtime: AppRuntime) async throws -> StandalonePairingFlowModel {
        #expect(await runtime.beginStandalonePairingFlow() == nil)
        return try #require(runtime.standaloneFlowSession?.model)
    }

    private func makeFixtureRuntime(json: String) throws -> (AppRuntime, URL) {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinRuntimeTest-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let config = AppComposition.makeFixtureConfigurationStore(dataDirectory: dir)
        let bridge = try AppStateBridge.fixture(json)
        bridge.shellInstanceDirectory = dir
        let env = AppEnvironment(
            appVersion: "0.1.0-test",
            dataDirectory: dir,
            scenario: .normal,
            clock: SystemClock(),
            uuid: UUID.init,
            configuration: config,
            activeInstance: config.activeInstance,
            usesFixtures: true,
            bridgeFactory: { _ in try AppStateBridge.fixture(json) },
            backgroundExecution: FakeBackgroundExecutionProvider()
        )
        return (AppRuntime(environment: env, bridge: bridge), dir)
    }

    private func makeUnpairedStandaloneRuntime() async throws -> (AppRuntime, URL) {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinRuntimeTest-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let config = try AppComposition.makeConfigurationStore(dataDirectory: dir)
        try config.activate(id: "standalone")
        let runtime = try #require(await AppRuntime.bootstrap(arguments: [], dataDirectory: dir))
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

    @Test("cached host and paired projections stay aligned across lifecycle transitions")
    func cachedProjectionsStayAligned() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        #expect(runtime.selectedHostId == bridge.selectedHostId)
        #expect(runtime.isPaired)

        await runtime.refreshSwitcher()
        #expect(runtime.selectedHostId == bridge.selectedHostId)

        let hostId = try #require(runtime.selectedHostId)
        runtime.handleDeepLink(.openSession(hostId: hostId, sessionId: "session-b"))
        #expect(runtime.selectedHostId == bridge.selectedHostId)

        #expect(await runtime.switchInstance(id: "cloud-production") == nil)
        let switched = try #require(runtime.bridge)
        #expect(runtime.selectedHostId == switched.selectedHostId)

        runtime.deviceDidReset()
        #expect(runtime.selectedHostId == nil)
        #expect(switched.selectedHostId == nil)
        #expect(!runtime.isPaired)

        runtime.enterRevoked()
        #expect(runtime.selectedHostId == nil)
        #expect(switched.selectedHostId == nil)
        #expect(!runtime.isPaired)
    }

    @Test("scene transitions are accepted immediately and track the phase")
    func scenePhaseTracksAcceptedTransitions() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.handleScenePhase(.inactive)
        #expect(runtime.scene.phase == .inactive)

        await runtime.handleScenePhase(.background)
        #expect(runtime.scene.phase == .background)
        #expect(runtime.scene.observationSuspended)

        await runtime.handleScenePhase(.active)
        #expect(runtime.scene.isActiveAndResumed)
    }

    @Test("a foreground return after background suspends observation until the resume settles")
    func foregroundReturnSuspendsUntilResume() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        #expect(runtime.conversation != nil)

        await runtime.handleScenePhase(.background)
        #expect(runtime.scene.observationSuspended)

        let resume = runtime.scenePhaseDidChange(.active)
        #expect(
            runtime.scene.observationSuspended,
            "Returning from a real background entry must keep the observation suspended until Core's watch has reconnected"
        )

        await resume.value
        #expect(runtime.scene.isActiveAndResumed)
    }

    @Test("a brief inactive notification between background and active keeps the pending resume")
    func briefInactiveKeepsBackgroundResume() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        #expect(runtime.conversation != nil)

        await runtime.handleScenePhase(.background)
        await runtime.handleScenePhase(.inactive)
        #expect(runtime.scene.observationSuspended)

        let resume = runtime.scenePhaseDidChange(.active)
        #expect(
            runtime.scene.observationSuspended,
            "A brief inactive notification must not erase the pending background resume"
        )

        await resume.value
        #expect(runtime.scene.isActiveAndResumed)
    }

    @Test("duplicate active notifications share one resume that settles the suspension")
    func duplicateActiveNotificationsShareOneResume() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        await runtime.handleScenePhase(.background)

        let first = runtime.scenePhaseDidChange(.active)
        let duplicate = runtime.scenePhaseDidChange(.active)
        #expect(runtime.scene.observationSuspended)

        await first.value
        await duplicate.value
        #expect(runtime.scene.isActiveAndResumed)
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
        bridge.shellInstanceDirectory = dir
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

        binding.reasoningError = BootstrapError.configuration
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

    @Test("refreshSwitcher repairs a selected Host that is no longer authorized")
    func refreshSwitcherRepairsStaleHostSelection() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let authorizedHost = try #require(bridge.hosts.first?.hostId)

        runtime.selectedHostId = "ghost-host"
        bridge.selectedHostId = "ghost-host"
        await runtime.refreshSwitcher()

        #expect(runtime.selectedHostId == authorizedHost)
        #expect(bridge.selectedHostId == authorizedHost)
        #expect(bridge.sessionHostId == authorizedHost)
    }

    @Test("refreshSwitcher loads the page without waiting for the shell refresh")
    func refreshSwitcherDoesNotWaitForShellRefresh() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(runtime.selectedHostId)

        var loads: [String] = []
        runtime.sessionLoadProbe = { loadHostId in loads.append(loadHostId) }

        // Hold the shell/directory control plane. A pull-to-refresh with an
        // authorized Host must finish its data-plane page load and end the
        // spinner without waiting for this refresh.
        bridge.hostsLoadStatus = .loading
        let gate = AsyncStream<Void>.makeStream()
        bridge.hostsLoadTask = Task {
            for await _ in gate.stream { break }
            bridge.hostsLoadStatus = .ready
        }

        await runtime.refreshSwitcher()

        #expect(loads == [hostId], "the refresh must load the selected Host's page")
        #expect(bridge.sessionHostId == hostId)
        #expect(
            bridge.hostsLoadStatus == .loading,
            "the background shell refresh must still be in flight"
        )

        gate.continuation.yield()
        #expect(await waitUntil { bridge.hostsLoadStatus == .ready })
    }

    @Test("background shell refresh closes conversation and settings when unpaired")
    func refreshSwitcherBackgroundShellClosesConversationWhenUnpaired() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(runtime.selectedHostId)
        let session = try #require(bridge.sessionRows.first)
        runtime.openConversation(hostId: hostId, session: session)
        runtime.router.presented = .settings
        #expect(runtime.conversation != nil)
        #expect(runtime.router.presented == .settings)

        // Hold the background shell refresh, then have it resolve with an
        // unpaired shell projection (matching a remote sign-out / revocation).
        bridge.hostsLoadStatus = .loading
        let gate = AsyncStream<Void>.makeStream()
        bridge.hostsLoadTask = Task {
            for await _ in gate.stream { break }
            bridge.apply(.shell(ProjectionFixtures.shell(
                revision: (bridge.shell?.revision ?? 0) + 100,
                auth: .signedOut,
                hosts: [],
                landing: .unpaired
            )))
            bridge.hostsLoadStatus = .ready
        }

        await runtime.refreshSwitcher()
        #expect(runtime.conversation != nil, "fast path finishes before the background shell resolves")

        gate.continuation.yield()
        let cleanedUp = await waitUntil {
            !runtime.isPaired && runtime.conversation == nil && runtime.router.presented == nil
        }
        #expect(cleanedUp, "background shell refresh must close conversation and settings when unpaired")
    }

    @Test("background shell refresh closes conversation when its Host is removed")
    func refreshSwitcherBackgroundShellClosesConversationWhenHostRemoved() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(runtime.selectedHostId)
        let session = try #require(bridge.sessionRows.first)
        runtime.openConversation(hostId: hostId, session: session)
        #expect(runtime.conversation?.hostId == hostId)

        // Hold the background shell refresh, then resolve with an empty Host
        // directory while still paired.
        bridge.hostsLoadStatus = .loading
        let gate = AsyncStream<Void>.makeStream()
        bridge.hostsLoadTask = Task {
            for await _ in gate.stream { break }
            bridge.apply(.shell(ProjectionFixtures.shell(
                revision: (bridge.shell?.revision ?? 0) + 100,
                auth: .paired,
                hosts: [],
                landing: .paired(activeHostId: "", landingSession: nil)
            )))
            bridge.hostsLoadStatus = .ready
        }

        await runtime.refreshSwitcher()
        #expect(runtime.conversation?.hostId == hostId)

        gate.continuation.yield()
        let cleanedUp = await waitUntil {
            runtime.conversation == nil && runtime.rootState == .empty(.noHosts)
        }
        #expect(cleanedUp, "background shell refresh must close the conversation when its Host disappears")
    }

    @Test("selectHostInSwitcher activates monitor and activeHost for the newly selected Host")
    func selectHostInSwitcherMovesMonitorToSelectedHost() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(runtime.selectedHostId)

        // Stop the monitor first so we can observe selectHostInSwitcher
        // restarting monitoring for the newly selected Host.
        await bridge.stopHostMonitorAndWait()
        #expect(!bridge.isHostMonitorActive)

        await runtime.selectHostInSwitcher(hostId)

        let active = await waitUntil { bridge.isHostMonitorActive }
        #expect(active, "switching Host must start monitoring the selected Host")
        #expect(runtime.selectedHostId == hostId)
        #expect(bridge.sessionHostId == hostId)
    }

    @Test("losing network pauses an open conversation immediately and recovery reattaches it")
    func networkLossPausesConversationAndRecoveryReattaches() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let ready = await waitUntil { bridge.conversation?.availability == .live }
        #expect(ready)

        await runtime.handleNetworkPathChange(isSatisfied: true, interfaceSignature: "wifi")
        await runtime.handleNetworkPathChange(isSatisfied: false, interfaceSignature: "")
        #expect(
            bridge.conversation?.availability == .reconnecting,
            "losing network must immediately move an open conversation out of live"
        )

        var dispatchedNetworkRestored = false
        var dispatchedStartHostMonitor = false
        bridge.actionObserver = { action in
            switch action {
            case .networkRestored: dispatchedNetworkRestored = true
            case .startHostMonitor: dispatchedStartHostMonitor = true
            default: break
            }
        }
        defer { bridge.actionObserver = nil }

        await runtime.handleNetworkPathChange(isSatisfied: true, interfaceSignature: "cellular")
        let recovered = await waitUntil { bridge.conversation?.availability == .live }
        #expect(recovered, "restoring network must automatically reattach the paused conversation")
        #expect(dispatchedNetworkRestored, "restoring network must dispatch .networkRestored to Core")
        #expect(!dispatchedStartHostMonitor, "Core's .networkRestored owns host monitoring")
    }

    @Test("BUG-64: network path change dispatches networkRestored without redundant startHostMonitor")
    func networkPathChangeDoesNotDispatchRedundantStartHostMonitor() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let ready = await waitUntil { bridge.conversation?.availability == .live }
        #expect(ready)

        // Seed initial active path.
        await runtime.handleNetworkPathChange(isSatisfied: true, interfaceSignature: "wifi")

        var networkRestoredCount = 0
        var startHostMonitorCount = 0
        bridge.actionObserver = { action in
            switch action {
            case .networkRestored:
                networkRestoredCount += 1
            case .startHostMonitor:
                startHostMonitorCount += 1
            default:
                break
            }
        }
        defer { bridge.actionObserver = nil }

        await runtime.handleNetworkPathChange(isSatisfied: true, interfaceSignature: "cellular")
        try? await Task.sleep(for: .milliseconds(50))

        #expect(networkRestoredCount == 1, "network path transition must dispatch .networkRestored")
        #expect(
            startHostMonitorCount == 0,
            "Core's networkRestored owns host monitoring; shell must not dispatch redundant .startHostMonitor"
        )
    }

    @Test("cross-host openConversation moves Host monitoring to the target Host")
    func openConversationCrossHostMovesMonitorToTargetHost() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(runtime.selectedHostId)
        let session = try #require(bridge.sessionRows.first)

        await bridge.stopHostMonitorAndWait()
        #expect(!bridge.isHostMonitorActive)

        // Simulate currently viewing another Host when a notification or deep
        // link opens a conversation on `hostId`.
        runtime.selectedHostId = "other-host"
        #expect(runtime.selectedHostId == "other-host")

        runtime.openConversation(hostId: hostId, sessionId: session.sessionId, title: session.title)
        let active = await waitUntil { bridge.isHostMonitorActive }
        #expect(active, "cross-host openConversation must move Host monitoring to the target Host")
        #expect(runtime.selectedHostId == hostId)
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

        runtime.rootState = .revoked
        await runtime.handleNetworkPathChange(isSatisfied: true, interfaceSignature: "cellular")
        #expect(
            bridge.conversation?.availability == .reconnecting,
            "a revoked shell must not reconnect"
        )

        runtime.rootState = .ready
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

    @Test("a Cloud sign-out does not clear the revoked state")
    func cloudSignOutDoesNotClearRevoked() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        runtime.enterRevoked()

        runtime.cloudDidSignOut()

        #expect(runtime.isRevoked)
        #expect(!runtime.isPaired)
    }

    @Test("a revoked runtime ignores a switcher refresh")
    func revokedRuntimeIgnoresSwitcherRefresh() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        runtime.enterRevoked()

        await runtime.refreshSwitcher()

        #expect(runtime.selectedHostId == nil)
        #expect(runtime.isRevoked)
    }

    @Test("a revoked runtime ignores a new deep link")
    func revokedRuntimeIgnoresDeepLink() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        runtime.enterRevoked()

        runtime.handleDeepLink(.openSession(hostId: "host-local", sessionId: "session-idle"))

        #expect(runtime.pendingDeepLink == nil)
        #expect(runtime.isRevoked)
    }

    @Test("the cached marker belongs only to the active conversation")
    func cachedMarkerIsScopedToActiveConversation() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        runtime.conversation = AppRuntime.ActiveConversation(
            hostId: "host-a",
            sessionId: "session-a",
            title: "A"
        )
        runtime.isOfflineCached = true

        #expect(runtime.isCachedConversation(hostId: "host-a", sessionId: "session-a"))
        #expect(!runtime.isCachedConversation(hostId: "host-a", sessionId: "session-b"))
        #expect(!runtime.isCachedConversation(hostId: "host-b", sessionId: "session-a"))
    }

    @Test("a device reset tears down an open pairing container")
    func deviceResetClearsInvitation() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        let model = try await openPairingFlow(runtime)
        model.updateInvitation(pairingInvitation)

        runtime.deviceDidReset()

        #expect(runtime.standaloneFlowSession == nil)
        #expect(!runtime.presentation.showsStandalonePairing)
        #expect(!runtime.isPaired)
    }

    @Test("a Cloud sign-out tears down an open pairing container")
    func cloudSignOutClearsInvitation() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let model = try await openPairingFlow(runtime)
        model.updateInvitation(pairingInvitation)

        runtime.cloudDidSignOut()

        #expect(runtime.standaloneFlowSession == nil)
        #expect(!runtime.presentation.showsStandalonePairing)
    }

    @Test("successful pairing with a queued invitation presents the discarded-link notice")
    func queuedPairingLinkNoticeOnSuccess() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        let model = try await openPairingFlow(runtime)
        await model.submitLink(pairingInvitation)
        #expect(await waitUntil { model.prompt != nil }, "Core must publish the confirmed prompt")

        await model.handleOpenURL(URL(string: queuedPairingInvitation)!)
        #expect(model.queuedLinkKey == .pairingLinkQueued)

        await model.confirm()

        #expect(await waitUntil { runtime.notice == .pairingLinkDiscarded })
        #expect(await waitUntil { runtime.isPaired })

        runtime.dismissNotice()
        #expect(runtime.notice == nil)
    }

    @Test("successful pairing without a queued invitation leaves no notice")
    func noQueuedPairingLinkNoticeOnSuccess() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        let model = try await openPairingFlow(runtime)
        #expect(!model.hasQueuedLink)
        await model.submitLink(pairingInvitation)
        #expect(await waitUntil { model.prompt != nil })

        await model.confirm()

        #expect(await waitUntil { runtime.standaloneFlowSession == nil })
        #expect(runtime.isPaired)
        #expect(runtime.notice == nil)
    }

    @Test("a retained pairing outcome does not complete a newly opened container")
    func retainedOutcomeDoesNotCompleteNewFlow() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        let first = try await openPairingFlow(runtime)
        await first.submitLink(pairingInvitation)
        #expect(await waitUntil { first.prompt != nil })
        await first.confirm()
        // The runtime detaches the container only once Core's confirmed outcome
        // has been reconciled; `isPaired` alone is already true for this
        // scenario shell from bootstrap.
        #expect(await waitUntil { runtime.standaloneFlowSession == nil })
        #expect(runtime.isPaired)

        // Core keeps the last terminal outcome in the projection until the next
        // attempt; a fresh container must not read it as its own completion.
        let second = try await openPairingFlow(runtime)
        #expect(!second.isCompleted)
        #expect(second.prompt == nil)
        await runtime.cancelStandalonePairingFlow()
    }

    @Test("a pairing notice is cleared by dismissal and an identity transition")
    func pairingNoticeClears() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        runtime.presentNotice(.pairingLinkDiscarded)
        runtime.dismissNotice()
        #expect(runtime.notice == nil)

        runtime.presentNotice(.pairingLinkDiscarded)
        runtime.enterRevoked()
        #expect(runtime.notice == nil)
    }

    @Test("launch restore is coalesced per activation and stale passes cannot publish")
    func launchRestoreCoalescesPerActivation() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        let gate = ForgetGate()
        var passes: [UInt64] = []
        let firstGeneration = runtime.activationGeneration
        runtime.launchRestoreProbe = { generation in
            passes.append(generation)
            if generation == firstGeneration {
                await gate.wait()
            }
        }

        let first = Task { await runtime.launchRestore() }
        #expect(await waitUntil { passes == [firstGeneration] })
        let sameGeneration = Task { await runtime.launchRestore() }
        try? await Task.sleep(for: .milliseconds(20))
        #expect(
            passes == [firstGeneration],
            "a concurrent call in the same activation must share the restore task"
        )

        runtime.activationGeneration &+= 1
        let nextGeneration = runtime.activationGeneration
        let replacement = Task { await runtime.launchRestore() }
        #expect(await waitUntil { passes.contains(nextGeneration) })
        await replacement.value

        gate.release()
        await first.value
        await sameGeneration.value
        #expect(passes == [firstGeneration, nextGeneration])
    }

    @Test("entering the revoked state clears pairing so no session action can continue")
    func revokedClearsPairedState() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        #expect(runtime.isPaired)
        runtime.pendingDeepLink = .openSession(
            hostId: "host-a",
            sessionId: "session-a"
        )

        runtime.enterRevoked()

        #expect(!runtime.isPaired)
        #expect(runtime.conversation == nil)
        #expect(!runtime.isOfflineCached)
        #expect(runtime.pendingDeepLink == nil)
    }

    @Test("a revoked runtime ignores a new conversation open")
    func revokedRuntimeIgnoresConversationOpen() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        runtime.enterRevoked()

        runtime.openConversation(hostId: "host-local", sessionId: "session-idle", title: "")

        #expect(runtime.conversation == nil)
    }

    @Test("a late pairing completion cannot clear the revoked state")
    func latePairingCompletionDoesNotClearRevoked() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        runtime.enterRevoked()

        runtime.finishPairing(hostId: "host-local")

        #expect(runtime.isRevoked)
        #expect(!runtime.isPaired)
    }

    @Test("a revoked session list with cached rows enters the revoked state")
    func revokedSessionListWithCachedRowsEntersRevoked() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "s-001",
          "session_list_revoked": true,
          "sessions": [
            {
              "session_id": "s-001",
              "title": "Cached session",
              "cwd": "/work",
              "created_at_unix_ms": 1,
              "updated_at_unix_ms": 2,
              "running": false,
              "agent_available": true,
              "blank": false,
              "parent_session_id": "",
              "origin": "native",
              "history_cursor": "",
              "source_capabilities": null,
              "queued_prompts": 0,
              "archived": false,
              "instance_id": ""
            }
          ]
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()

        // Core publishes the revoked projection through the bridge observer,
        // which hops to the main actor asynchronously; the sibling conversation
        // test already waits for the same transition.
        let revoked = await waitUntil { runtime.isRevoked }
        #expect(revoked)
        #expect(!runtime.isPaired)
        #expect(runtime.conversation == nil)
    }

    @Test("a revoked conversation observation enters the revoked state")
    func revokedConversationObservationEntersRevoked() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "s-001",
          "session_history_revoked": true,
          "sessions": [
            {
              "session_id": "s-001",
              "title": "Cached session",
              "cwd": "/work",
              "created_at_unix_ms": 1,
              "updated_at_unix_ms": 2,
              "running": false,
              "agent_available": true,
              "blank": false,
              "parent_session_id": "",
              "origin": "native",
              "history_cursor": "",
              "source_capabilities": null,
              "queued_prompts": 0,
              "archived": false,
              "instance_id": ""
            }
          ]
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        let revoked = await waitUntil { runtime.isRevoked }

        #expect(revoked)
        #expect(!runtime.isPaired)
    }

    @Test("a direct bridge retry routes a revoked conversation open")
    func directBridgeRevokedOpenRoutesToRevoked() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "",
          "session_history_revoked": true,
          "sessions": [
            {
              "session_id": "s-001",
              "title": "Cached session",
              "cwd": "/work",
              "created_at_unix_ms": 1,
              "updated_at_unix_ms": 2,
              "running": false,
              "agent_available": true,
              "blank": false,
              "parent_session_id": "",
              "origin": "native",
              "history_cursor": "",
              "source_capabilities": null,
              "queued_prompts": 0,
              "archived": false,
              "instance_id": ""
            }
          ]
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        #expect(!runtime.isRevoked)
        await runtime.bridge?.openConversation(
            hostId: "studio-mac",
            sessionId: "s-001",
            title: "Cached session"
        )
        let revoked = await waitUntil { runtime.isRevoked }

        #expect(revoked)
    }

    @Test("revocation removes downloaded attachment files and decoded images")
    func revocationClearsIdentityScopedFiles() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "s-001",
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let dataDirectory = try #require(runtime.bridge?.shellInstanceDirectory)
        let downloads = dataDirectory.appendingPathComponent("downloads", isDirectory: true)
        try FileManager.default.createDirectory(at: downloads, withIntermediateDirectories: true)
        let file = downloads.appendingPathComponent("host-local/session-idle/report.txt")
        try FileManager.default.createDirectory(
            at: file.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        try Data("secret".utf8).write(to: file)

        runtime.enterRevoked()

        #expect(!FileManager.default.fileExists(atPath: downloads.path))
    }

    #if DEBUG
    @Test("an unknown scenario id fails instead of falling back to another scenario")
    func scenarioBridgeReturnsNilForUnknownID() throws {
        let scenario = Scenario(
            id: "does.not.exist",
            category: .conversation,
            title: "Unknown",
            notes: "Not a Core scenario."
        )

        #expect(AppComposition.makeScenarioBridge(for: scenario) == nil)
    }
    #endif

    @Test("a revoked send routes the runtime to the revoked state")
    func revokedSendRoutesToRevoked() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "s-001",
          "send_revoked": true,
          "sessions": [
            {
              "session_id": "s-001",
              "title": "Cached session",
              "cwd": "/work",
              "created_at_unix_ms": 1,
              "updated_at_unix_ms": 2,
              "running": false,
              "agent_available": true,
              "blank": false,
              "parent_session_id": "",
              "origin": "native",
              "history_cursor": "",
              "source_capabilities": null,
              "queued_prompts": 0,
              "archived": false,
              "instance_id": ""
            }
          ]
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        let ready = await waitUntil {
            runtime.bridge?.openHostId == "studio-mac"
                && runtime.bridge?.openSessionId == "s-001"
        }
        #expect(ready)
        runtime.bridge?.draftText = "hello"
        await runtime.bridge?.send(delivery: .send)
        // The fixture's revoked projection is published through the bridge
        // observer, which hops to the main actor asynchronously; a loaded
        // simulator can delay that hop past the default short poll window.
        let revoked = await waitUntil({ runtime.isRevoked }, timeout: .seconds(10))

        #expect(revoked)
    }

    @Test("a revoked session-details read routes the runtime to the revoked state")
    func revokedSessionDetailsReadRoutesToRevoked() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "",
          "session_details_revoked": true,
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        #expect(!runtime.isRevoked)
        await runtime.bridge?.loadSessionDetails(
            hostId: "studio-mac",
            sessionId: "s-001"
        )
        let revoked = await waitUntil { runtime.isRevoked }

        #expect(revoked)
    }

    @Test("a revoked hidden-session detail refresh routes the runtime to revoked")
    func revokedHiddenSessionDetailRefreshRoutesToRevoked() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "s-hidden",
          "session_details_revoked": true,
          "sessions": [
            {
              "session_id": "s-other",
              "title": "Other session",
              "cwd": "/work",
              "created_at_unix_ms": 1,
              "updated_at_unix_ms": 2,
              "running": false,
              "agent_available": true,
              "blank": false,
              "parent_session_id": "",
              "origin": "native",
              "history_cursor": "",
              "source_capabilities": null,
              "queued_prompts": 0,
              "archived": false,
              "instance_id": ""
            }
          ]
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        let revoked = await waitUntil { runtime.isRevoked }

        #expect(revoked)
    }

    @Test("a revoked draft load during conversation open routes to revoked")
    func revokedDraftLoadRoutesToRevoked() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "s-001",
          "draft_revoked": true,
          "sessions": [
            {
              "session_id": "s-001",
              "title": "Cached session",
              "cwd": "/work",
              "created_at_unix_ms": 1,
              "updated_at_unix_ms": 2,
              "running": false,
              "agent_available": true,
              "blank": false,
              "parent_session_id": "",
              "origin": "native",
              "history_cursor": "",
              "source_capabilities": null,
              "queued_prompts": 0,
              "archived": false,
              "instance_id": ""
            }
          ]
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        let revoked = await waitUntil { runtime.isRevoked }

        #expect(revoked)
    }

    @Test("a revoked pairing start routes the runtime to the revoked state")
    func revokedPairingStartRoutesToRevoked() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "",
          "pairing_revoked": true,
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        let model = try await openPairingFlow(runtime)
        await model.submitLink(
            "whalerein://pair?v=1&access=https%3A%2F%2Fhost.example&token=token-1234&host=studio-mac"
        )
        let revoked = await waitUntil { runtime.isRevoked }

        #expect(revoked)
    }

    @Test("a revoked Cloud auth cancel routes the runtime to the revoked state")
    func revokedCloudAuthCancelRoutesToRevoked() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "",
          "cloud_auth_cancel_revoked": true,
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        await runtime.bridge?.cloudAuthCancel()
        let revoked = await waitUntil { runtime.isRevoked }

        #expect(revoked)
    }

    @Test("a revoked session create routes the runtime to the revoked state")
    func revokedSessionCreateRoutesToRevoked() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "",
          "create_revoked": true,
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        _ = await runtime.bridge?.createSession(
            hostId: "studio-mac",
            request: SessionCreateRequest(
                cwd: nil,
                workspaceId: nil,
                agentPreset: nil,
                preferredSessionId: nil,
                instanceId: nil
            )
        )
        let revoked = await waitUntil { runtime.isRevoked }

        #expect(revoked)
    }

    @Test("a revoked default-host selection routes the runtime to the revoked state")
    func revokedDefaultHostSelectionRoutesToRevoked() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "",
          "default_host_revoked": true,
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        _ = await runtime.bridge?.selectDefaultHost("studio-mac")
        let revoked = await waitUntil { runtime.isRevoked }

        #expect(revoked)
    }

    @Test("a revoked device-revocation failure routes the runtime to the revoked state")
    func revokedDeviceRevocationFailureRoutesToRevoked() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "",
          "revoke_device_revoked": true,
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        _ = try? await runtime.bridge?.revokeDevice()
        let revoked = await waitUntil { runtime.isRevoked }

        #expect(revoked)
    }

    @Test("a revoked shell refresh during launch restore enters the revoked state")
    func revokedShellRefreshDuringLaunchEntersRevoked() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "",
          "shell_revoked": true,
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()

        #expect(runtime.isRevoked)
    }

    @Test("a revoked diagnostics capture routes the runtime to the revoked state")
    func revokedDiagnosticsCaptureRoutesToRevoked() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "",
          "diagnostics_revoked": true,
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        await runtime.diagnostics.load()
        let revoked = await waitUntil { runtime.isRevoked }

        #expect(revoked)
    }

    @Test("a revoked host-monitor start routes the runtime to the revoked state")
    func revokedHostMonitorStartRoutesToRevoked() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "",
          "host_monitor_revoked": true,
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()
        let revoked = await waitUntil { runtime.isRevoked }

        #expect(revoked)
    }

    @Test("a failed forget after revocation preserves state and surfaces the error")
    func failedForgetAfterRevocationPreservesState() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "s-001",
          "forget_device_failure": true,
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        runtime.enterRevoked()

        await runtime.forgetAfterRevocation()

        #expect(runtime.isRevoked)
        #expect(runtime.revocationForgetError == .conflict)
    }

    @Test("removing the Local CA switches away from the active Local instance first")
    func removeLocalCASwitchesAway() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "s-001",
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }
        let config = try #require(runtime.environment.configuration)
        _ = try config.enableLocal(pem: "pem-bundle")

        #expect(await runtime.switchInstance(id: "cloud-local") == nil)
        #expect(runtime.activeInstance?.id == "cloud-local")

        #expect(await runtime.removeLocalCA() == nil)
        #expect(config.configuration.instance(id: "cloud-local") == nil)
        #expect(runtime.activeInstance?.id != "cloud-local")
    }

    @Test("switching instances drops a deep link that belonged to the old instance")
    func switchInstanceDropsPendingDeepLink() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "s-001",
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }
        runtime.pendingDeepLink = .openSession(
            hostId: "studio-mac",
            sessionId: "s-001"
        )

        #expect(await runtime.switchInstance(id: "cloud-production") == nil)
        #expect(runtime.pendingDeepLink == nil)
    }

    @Test("a deep link for a Host absent from a ready shell is discarded")
    func missingHostDeepLinkIsDiscarded() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "s-001",
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()

        runtime.handleDeepLink(.openSession(hostId: "missing-host", sessionId: "s-001"))

        #expect(await waitUntil { runtime.pendingDeepLink == nil })
    }

    @Test("a missing Host deep link is discarded after a failed Host load")
    func missingHostDeepLinkAfterFailedHostLoadIsDiscarded() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "s-001",
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        bridge.hostsLoadStatus = .failed

        runtime.handleDeepLink(.openSession(hostId: "missing-host", sessionId: "s-001"))

        #expect(await waitUntil { runtime.pendingDeepLink == nil })
    }

    @Test("a missing Host deep link is discarded during launch bootstrap")
    func missingHostDeepLinkIsDiscardedDuringBootstrap() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        runtime.pendingDeepLink = .openSession(
            hostId: "missing-host",
            sessionId: "s-001"
        )

        await runtime.launchRestore()

        #expect(runtime.pendingDeepLink == nil)
    }

    @Test("a late forget after revocation cannot reset a replaced runtime")
    func lateForgetAfterGenerationChangeIsIgnored() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let gate = ForgetGate()
        bridge.dispatchInterceptor = { action, _ in
            guard case .forgetDevice = action else { return false }
            await gate.wait()
            return true
        }

        let forget = Task { await runtime.forgetAfterRevocation() }
        #expect(await waitUntil { gate.isWaiting })
        runtime.activationGeneration &+= 1
        runtime.isPaired = true
        gate.release()
        await forget.value

        #expect(runtime.isPaired)
    }

    @Test("a fork that straddles an identity transition cannot open, notice, or fail")
    func forkAcrossRevocationIsDropped() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        let sessionId = "session-a"
        let gate = ForgetGate()
        bridge.dispatchInterceptor = { action, _ in
            guard case .forkSessionAt = action else { return false }
            await gate.wait()
            return true
        }
        runtime.presentation.forkingSessionId = "\(hostId)/\(sessionId)"

        let fork = Task {
            await RootFlowPresentation(app: runtime).runFork(hostId: hostId, sessionId: sessionId)
        }
        #expect(await waitUntil { gate.isWaiting })
        runtime.enterRevoked()
        gate.release()
        await fork.value

        #expect(runtime.presentation.forkingSessionId == nil)
        #expect(runtime.presentation.forkFailure == nil)
        #expect(runtime.notice == nil)
        #expect(runtime.conversation == nil)
    }

    @Test("a late fork completion after navigation becomes a notice instead of stealing navigation")
    func lateForkAfterNavigationDoesNotStealNavigation() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        let sessionId = "session-a"
        let gate = ForgetGate()
        bridge.dispatchInterceptor = { action, _ in
            guard case .forkSessionAt = action else { return false }
            await gate.wait()
            // Let Core execute the fork after the gate opens so the test
            // observes the real confirmed-child completion, not a synthetic one.
            return false
        }
        let flow = RootFlowPresentation(app: runtime)
        flow.startFork(hostId: hostId, sessionId: sessionId)
        #expect(await waitUntil { gate.isWaiting })

        // The user moves to another session while the fork is still in flight.
        runtime.openConversation(hostId: hostId, sessionId: "session-b", title: "Alpha follow-up")
        #expect(runtime.presentation.forkingSessionId == nil)
        gate.release()
        #expect(await waitUntil { runtime.notice != nil })

        #expect(runtime.conversation?.sessionId == "session-b")
        #expect(runtime.presentation.forkingSessionId == nil)
        #expect(runtime.presentation.forkFailure == nil)
        if case let .sessionCreated(noticeHost, childId, _)? = runtime.notice {
            #expect(noticeHost == hostId)
            #expect(childId == "session-a-fork")
        } else {
            Issue.record("expected the confirmed late fork to become a session-created notice")
        }
    }

    @Test("a late fork cannot dismiss a newly presented create sheet or steal navigation")
    func lateForkAfterPresentingCreateSheetPreservesTheNewSurface() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        let gate = ForgetGate()
        bridge.dispatchInterceptor = { action, _ in
            guard case .forkSessionAt = action else { return false }
            await gate.wait()
            return false
        }
        let flow = RootFlowPresentation(app: runtime)
        let before = runtime.conversation?.sessionId
        flow.startFork(hostId: hostId, sessionId: "session-a")
        #expect(await waitUntil { gate.isWaiting })
        flow.presentCreateSheet(hostId: hostId)
        #expect(runtime.presentation.showsCreate)
        #expect(
            runtime.presentation.forkingSessionId == nil,
            "opening another root sheet supersedes the fork's ownership of the surface"
        )
        gate.release()
        #expect(await waitUntil { runtime.notice != nil })
        #expect(runtime.presentation.showsCreate)
        #expect(runtime.presentation.createHostId == hostId)
        #expect(runtime.presentation.forkFailure == nil)
        #expect(runtime.presentation.forkingSessionId == nil)
        #expect(runtime.conversation?.sessionId == before)
        if case let .sessionCreated(noticeHost, childId, _)? = runtime.notice {
            #expect(noticeHost == hostId)
            #expect(childId == "session-a-fork")
        } else {
            Issue.record("expected the confirmed late fork to become a session-created notice")
        }
    }

    @Test("a late fork cannot dismiss Conversation Details or replace it with the child")
    func lateForkAfterShowingDetailsPreservesTheManagementSheet() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        let gate = ForgetGate()
        bridge.dispatchInterceptor = { action, _ in
            guard case .forkSessionAt = action else { return false }
            await gate.wait()
            return false
        }
        let flow = RootFlowPresentation(app: runtime)
        let before = runtime.conversation?.sessionId
        flow.startFork(hostId: hostId, sessionId: "session-a")
        #expect(await waitUntil { gate.isWaiting })
        flow.showDetails(hostId: hostId, sessionId: "session-b")
        #expect(
            runtime.presentation.forkingSessionId == nil,
            "presenting Details dismisses the old fork progress surface"
        )
        gate.release()
        #expect(await waitUntil { runtime.notice != nil })
        if case let .details(detailsHost, detailsSession)? = runtime.presentation.management {
            #expect(detailsHost == hostId)
            #expect(detailsSession == "session-b")
        } else {
            Issue.record("the newly opened Details sheet was dismissed by the late fork")
        }
        #expect(runtime.presentation.forkFailure == nil)
        #expect(runtime.conversation?.sessionId == before)
        if case let .sessionCreated(_, childId, _)? = runtime.notice {
            #expect(childId == "session-a-fork")
        } else {
            Issue.record("expected the confirmed late fork to become a session-created notice")
        }
    }

    @Test("a late fork cannot navigate behind Settings after the user opens it")
    func lateForkAfterOpeningSettingsKeepsTheRouteAndBecomesANotice() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        let gate = ForgetGate()
        bridge.dispatchInterceptor = { action, _ in
            guard case .forkSessionAt = action else { return false }
            await gate.wait()
            return false
        }
        let flow = RootFlowPresentation(app: runtime)
        let before = runtime.conversation?.sessionId
        flow.startFork(hostId: hostId, sessionId: "session-a")
        #expect(await waitUntil { gate.isWaiting })
        flow.openSettings()
        #expect(runtime.router.presented == .settings)
        #expect(
            runtime.presentation.forkingSessionId == nil,
            "opening Settings supersedes the fork's presentation ownership"
        )
        gate.release()
        #expect(await waitUntil { runtime.notice != nil })
        #expect(runtime.router.presented == .settings)
        #expect(runtime.presentation.forkFailure == nil)
        #expect(runtime.conversation?.sessionId == before)
        if case let .sessionCreated(_, childId, _)? = runtime.notice {
            #expect(childId == "session-a-fork")
        } else {
            Issue.record("expected the confirmed late fork to become a session-created notice")
        }
    }

    @Test("a revoked shell snapshot drives the revoked root state")
    func revokedShellSnapshotDrivesRootState() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "s-001",
          "shell_revoked": true,
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }

        await runtime.launchRestore()

        #expect(runtime.bridge?.shell?.access == AccessState.revoked)
        #expect(runtime.rootState == .revoked)
        #expect(runtime.isRevoked)
    }

    @Test("an upgrade-required shell access snapshot drives the upgrade root state")
    func upgradeRequiredShellAccessDrivesRootState() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        var snapshot = try #require(bridge.shell)
        snapshot.revision += 1
        snapshot.access = .upgradeRequired(
            AppError(code: .protocolIncompatible, retryable: false)
        )

        bridge.apply(.shell(snapshot))

        #expect(runtime.rootState == .upgradeRequired(.protocolIncompatible))
    }

    @Test("an unpaired upgrade-required retry returns to the invitation root once compatible")
    func unpairedUpgradeRetryClearsBlockingRoot() async throws {
        let (runtime, dir) = try await makeUnpairedStandaloneRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        // A pairing-time incompatibility leaves the runtime unpaired with an
        // upgrade root but no Core access block; the retry must clear it once
        // the authoritative shell refresh proves the Host is usable again.
        runtime.didFinishLaunchRestore = true
        runtime.applyUnobservedAccessFailure(.protocolIncompatible)
        #expect(runtime.rootContent == .upgradeRequired)

        await runtime.retryBlockedRoot()

        #expect(!runtime.isPaired)
        #expect(runtime.rootState != .upgradeRequired(.protocolIncompatible))
        #expect(runtime.rootContent == .standalonePairing)
    }

    @Test("cold start issues one Bootstrap and no separate shell or session load")
    func coldStartDispatchesSingleBootstrap() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        let bridge = try #require(runtime.bridge)
        var actions: [String] = []
        bridge.actionObserver = { action in
            switch action {
            case .bootstrap: actions.append("bootstrap")
            case .refreshShell: actions.append("refreshShell")
            case .loadSessions: actions.append("loadSessions")
            case .loadSessionsFor: actions.append("loadSessionsFor")
            case .startHostMonitor: actions.append("startHostMonitor")
            case .resume: actions.append("resume")
            default: break
            }
        }

        await runtime.launchRestore()

        #expect(
            actions.filter { $0 == "bootstrap" }.count == 1,
            "the cold start must dispatch exactly one Bootstrap"
        )
        #expect(!actions.contains("refreshShell"), "Bootstrap owns the shell refresh")
        #expect(!actions.contains("loadSessions"), "Bootstrap owns the first session page")
        #expect(!actions.contains("loadSessionsFor"))
        #expect(!actions.contains("startHostMonitor"), "Bootstrap starts the Host monitor")
        #expect(runtime.rootState == .ready || runtime.conversation != nil)
        #expect(!(runtime.bridge?.sessionRows.isEmpty ?? true))
    }

    @Test("a deep link opened during launch restore is not replaced by the default route")
    func deepLinkDuringLaunchRestoreIsNotReplaced() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        let gate = ForgetGate()
        var passes = 0
        runtime.launchRestoreProbe = { _ in
            passes += 1
            if passes == 1 { await gate.wait() }
        }

        let restore = Task { await runtime.launchRestore() }
        #expect(await waitUntil { passes == 1 })

        runtime.handleDeepLink(.openSession(hostId: "host-local", sessionId: "session-b"))
        gate.release()
        await restore.value

        #expect(runtime.conversation?.sessionId == "session-b")
        #expect(runtime.pendingDeepLink == nil)
        #expect(runtime.rootState == .ready)
    }

    @Test("a deep link for a missing Host resolves when the in-flight Host load completes")
    func deepLinkResolvesAfterHostLoadCompletes() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        runtime.closeConversation()

        let target = AppRuntime.DeepLinkTarget.openSession(
            hostId: "host-local",
            sessionId: "session-b"
        )
        var stale = try #require(bridge.shell)
        stale.revision += 1
        stale.hosts = []
        bridge.apply(.shell(stale))
        bridge.hostsLoadStatus = .loading

        runtime.handleDeepLink(target)
        #expect(runtime.pendingDeepLink == target)
        #expect(runtime.conversation == nil)

        await runtime.refreshSwitcher()
        #expect(runtime.pendingDeepLink == nil)
        #expect(runtime.conversation?.sessionId == "session-b")
        #expect(runtime.rootState == .ready)
    }

    @Test("a deep link opened on another Host is not reset by a switcher refresh reading a stale landing")
    func refreshSwitcherKeepsDeepLinkHostOverStaleLanding() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        runtime.closeConversation()
        var shell = try #require(bridge.shell)
        let hostA = try #require(shell.hosts.first)
        var hostB = hostA
        hostB.hostId = "host-b"
        hostB.displayName = "Host B"
        hostB.pairedLocally = true
        hostB.inCloudDirectory = false
        shell.hosts = [hostA, hostB]
        shell.activeHost = hostA.hostId
        shell.defaultHost = hostA.hostId
        shell.landing = .paired(activeHostId: hostA.hostId, landingSession: nil)
        shell.revision &+= 1
        bridge.apply(.shell(shell))
        // Keep the synthetic two-Host fixture authoritative while the deep
        // link's UI navigation actions are dispatched; the scenario backend
        // only knows the original Host.
        bridge.dispatchInterceptor = { _, _ in true }
        bridge.hostsLoadStatus = .ready

        runtime.handleDeepLink(.openSession(hostId: "host-b", sessionId: "session-b"))
        #expect(runtime.conversation?.hostId == "host-b")
        // The SetActiveHost dispatch is asynchronous; model Core's landing still
        // naming the old Host when the switcher refresh reads it.
        bridge.apply(.shell(shell))
        bridge.hostsLoadStatus = .loading
        var loads: [String] = []
        runtime.sessionLoadProbe = { hostId in loads.append(hostId) }

        await runtime.refreshSwitcher()

        #expect(runtime.selectedHostId == "host-b")
        #expect(bridge.selectedHostId == "host-b")
        #expect(loads.last == "host-b")
        #expect(runtime.conversation?.hostId == "host-b")
    }

    @Test("explicit Host B switch survives a switcher refresh while a Host A conversation stays open")
    func refreshSwitcherHonorsExplicitSelectionOverOpenConversation() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        let bridge = try #require(runtime.bridge)

        // Start from a settled paired shell instead of `launchRestore`, whose
        // Core-owned background bootstrap branches can still publish a fresh
        // single-Host shell over a synthetic fixture. Add a second authorized
        // Host; the scenario backend only knows the original Host.
        var shell = try #require(bridge.shell)
        let hostA = try #require(shell.hosts.first)
        var hostB = hostA
        hostB.hostId = "host-b"
        hostB.displayName = "Host B"
        hostB.pairedLocally = true
        hostB.inCloudDirectory = false
        shell.hosts = [hostA, hostB]
        shell.activeHost = hostA.hostId
        shell.defaultHost = hostA.hostId
        shell.landing = .paired(activeHostId: hostA.hostId, landingSession: nil)
        shell.revision &+= 1
        bridge.apply(.shell(shell))
        bridge.hostsLoadStatus = .ready
        defer { bridge.dispatchInterceptor = nil }

        // Hold B's first page load (the one `selectHostInSwitcher` starts) so
        // the list view's `prepare` window stays open: the selected Host is B
        // while the loaded list still belongs to A.
        var releaseB: CheckedContinuation<Void, Never>?
        var bStarted = false
        bridge.dispatchInterceptor = { action, _ in
            switch action {
            case .loadSessions(let hostId) where hostId == "host-b":
                if !bStarted {
                    bStarted = true
                    await withCheckedContinuation { releaseB = $0 }
                }
                return false
            case .loadSessions:
                return false
            default:
                // Keep the synthetic two-Host shell authoritative and skip
                // monitor/active-Host dispatches the scenario cannot model.
                return true
            }
        }
        await bridge.loadSessions(hostId: "host-local")

        let session = try #require(bridge.sessionRows.first)
        runtime.openConversation(hostId: "host-local", session: session)
        #expect(runtime.conversation?.hostId == "host-local")
        #expect(runtime.selectedHostId == "host-local")
        #expect(bridge.hosts.map(\.hostId) == ["host-local", "host-b"])

        var loads: [String] = []
        runtime.sessionLoadProbe = { loads.append($0) }

        let switchTask = Task { await runtime.selectHostInSwitcher("host-b") }
        let enteredWindow = await waitUntil {
            bStarted && releaseB != nil && runtime.selectedHostId == "host-b"
        }
        #expect(enteredWindow, "selecting Host B sets the explicit selection before B's page lands")
        #expect(bridge.sessionHostId == "host-local", "the loaded list still belongs to A in this window")

        // This is the window in which `SessionListView.prepare` observes
        // `sessionHostId != selectedHostId` and calls `onRefresh` (refreshSwitcher).
        await runtime.refreshSwitcher()

        #expect(
            runtime.selectedHostId == "host-b",
            "pull-to-refresh must keep the explicit Host choice instead of snapping to the open conversation's Host"
        )
        #expect(bridge.selectedHostId == "host-b")
        #expect(!loads.contains("host-local"), "refresh must not reload Host A over the explicit Host B selection")
        #expect(runtime.conversation?.hostId == "host-local", "the open conversation keeps its own Host scope")

        releaseB?.resume()
        await switchTask.value
        #expect(runtime.selectedHostId == "host-b")
        #expect(bridge.sessionHostId == "host-b")
        #expect(runtime.conversation?.hostId == "host-local")
    }

    @Test("switching instances clears identity-scoped state owned by the old activation")
    func switchInstanceClearsIdentityScopedState() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "s-001",
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }
        let previousBridge = try #require(runtime.bridge)
        // Seed everything the previous identity owned: its sheets carry
        // identity-scoped session data and one-shot notices/links.
        runtime.presentation.management = .details(hostId: "studio-mac", sessionId: "s-001")
        runtime.presentation.createHostId = "studio-mac"
        runtime.presentation.showsCreate = true
        runtime.presentNotice(.sessionCreated(hostId: "studio-mac", sessionId: "s-001", title: nil))
        runtime.standaloneSwitchError = .bridgeUnavailable(.unavailable)
        runtime.pendingDeepLink = .openSession(hostId: "studio-mac", sessionId: "s-001")

        #expect(await runtime.switchInstance(id: "cloud-production") == nil)

        // The activation was rebuilt rather than carried over.
        #expect(runtime.activeInstance?.id == "cloud-production")
        #expect(runtime.bridge !== previousBridge)
        // Sheets and one-shot presentation from the old identity are gone.
        #expect(runtime.presentation.management == nil)
        #expect(!runtime.presentation.showsCreate)
        #expect(runtime.presentation.createHostId == nil)
        #expect(runtime.notice == nil)
        #expect(runtime.standaloneSwitchError == nil)
        #expect(runtime.pendingDeepLink == nil)
        // The fixture document for the new instance lists no sessions, so the
        // documented end state is an empty session list for its only Host, not
        // a conversation left open by the previous activation.
        #expect(runtime.conversation == nil)
        #expect(runtime.selectedHostId == "studio-mac")
        #expect(runtime.rootState == .empty(.noSessions))
    }

    @Test("switching instances discards an open standalone pairing container")
    func switchInstanceDiscardsStandaloneFlow() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "s-001",
          "sessions": []
        }
        """
        let (runtime, dir) = try makeFixtureRuntime(json: json)
        defer { try? FileManager.default.removeItem(at: dir) }
        #expect(await runtime.beginStandalonePairingFlow() == nil)
        #expect(runtime.standaloneFlowSession != nil)
        #expect(runtime.presentation.showsStandalonePairing)

        #expect(await runtime.switchInstance(id: "cloud-production") == nil)

        // The container belongs to the activation that opened it: a service
        // switch destroys the temporary bridge along with the presentation.
        #expect(runtime.standaloneFlowSession == nil)
        #expect(!runtime.presentation.showsStandalonePairing)
        #expect(runtime.activeInstance?.id == "cloud-production")
    }

    @Test("retryConfiguration clears activation-scoped state when the reloaded document replaces the runtime")
    func retryConfigurationClearsActivationScopedState() async throws {
        let rootDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinRetryStateTest-\(UUID().uuidString)", isDirectory: true)
        let document = AppStorageLocations.appConfigurationURL(in: rootDir)
        try FileManager.default.createDirectory(
            at: document.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        defer { try? FileManager.default.removeItem(at: rootDir) }
        try "version = 1\n[app\n".write(to: document, atomically: true, encoding: .utf8)
        let runtime = try #require(await AppRuntime.bootstrap(arguments: [], dataDirectory: rootDir))
        #expect(runtime.activeInstance == nil)

        runtime.presentNotice(.pairingLinkDiscarded)
        runtime.standaloneSwitchError = .bridgeUnavailable(.unavailable)
        runtime.pendingDeepLink = .openSession(hostId: "old-host", sessionId: "old-session")

        try FileManager.default.removeItem(at: document)
        #expect(await runtime.retryConfiguration())
        #expect(runtime.activeInstance?.id == "cloud-production")
        #expect(runtime.notice == nil)
        #expect(runtime.standaloneSwitchError == nil)
        #expect(runtime.pendingDeepLink == nil)
    }

    @Test("a pairing link during launch opens the root container and survives the restore")
    func startupPairingLinkOpensRootContainer() async throws {
        let (runtime, dir) = try await makeUnpairedStandaloneRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        #expect(!runtime.isPaired)
        let gate = ForgetGate()
        runtime.launchRestoreProbe = { _ in await gate.wait() }
        let restore = Task { await runtime.launchRestore() }
        #expect(await waitUntil { gate.isWaiting })

        // The unpaired root already owns the container; the link is forwarded into
        // it and no modal route is stacked under the root.
        #expect(await runtime.beginStandalonePairingFlow(presentation: .root) == nil)
        let session = try #require(runtime.standaloneFlowSession)
        // A malformed pairing link keeps the container open and still reaches
        // Core, whose typed parse failure is projected back to the flow (no
        // network attempt is started for an invalid invitation).
        let malformedLink = "whalerein://pair?token=short"
        await runtime.handleOpenURL(URL(string: malformedLink)!)
        #expect(!session.isTemporary)
        #expect(runtime.presentation.standalonePairingIsRoot)
        #expect(runtime.router.presented == nil)
        #expect(session.model.invitationText == malformedLink)

        gate.release()
        await restore.value
        #expect(runtime.rootContent == .standalonePairing)
        #expect(runtime.standaloneFlowSession === session, "the restore keeps the same container")
        #expect(runtime.router.presented == nil)
    }

    @Test("identity reset purges only the active instance's staged upload bytes")
    func identityResetPurgesStagedUploadBytes() async throws {
        let (runtime, dir) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: dir) }
        let activeDir = try #require(runtime.bridge?.shellInstanceDirectory)
        let activeStaging = LocalUploadStaging.forShellInstanceDirectory(activeDir)
        try activeStaging.prepare()
        let activeMarker = activeStaging.rootDirectory
            .appendingPathComponent("identity-reset-\(UUID().uuidString).png", isDirectory: false)
        try Data("private".utf8).write(to: activeMarker)

        // A sibling instance's staged draft uploads must stay untouched when
        // another identity is forgotten or signed out.
        let siblingDir = AppStorageLocations.instanceDirectory(in: dir, instanceId: "sibling-instance")
        let siblingStaging = LocalUploadStaging.forShellInstanceDirectory(siblingDir)
        try siblingStaging.prepare()
        let siblingMarker = siblingStaging.rootDirectory
            .appendingPathComponent("sibling-\(UUID().uuidString).png", isDirectory: false)
        try Data("sibling".utf8).write(to: siblingMarker)

        #expect(FileManager.default.fileExists(atPath: activeMarker.path))
        #expect(FileManager.default.fileExists(atPath: siblingMarker.path))

        runtime.activation.clearIdentityScopedFiles()

        #expect(
            !FileManager.default.fileExists(atPath: activeMarker.path),
            "a signed-out identity must not leave picked attachment bytes staged"
        )
        #expect(
            FileManager.default.fileExists(atPath: siblingMarker.path),
            "resetting one identity must not delete a sibling instance's staged uploads"
        )
    }
}
