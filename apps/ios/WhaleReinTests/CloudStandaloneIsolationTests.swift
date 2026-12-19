// Mode isolation between Cloud and Standalone: Cloud never presents invitation
// pairing, the welcome secondary action switches first, and a Standalone
// pairing deep link in Cloud raises a switch confirmation.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Cloud/Standalone mode isolation")
@MainActor
struct CloudStandaloneIsolationTests {
    @MainActor
    private final class SwitchGate {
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

    private static func appSourceRoot() -> URL? {
        var directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        for _ in 0..<4 {
            let candidate = directory.appendingPathComponent("WhaleRein", isDirectory: true)
            if FileManager.default.fileExists(atPath: candidate.path) {
                return candidate
            }
            directory.deleteLastPathComponent()
        }
        return nil
    }

    private func source(_ relativePath: String) throws -> String {
        let root = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        return try String(contentsOf: root.appendingPathComponent(relativePath), encoding: .utf8)
    }

    private func makeRuntime(
        activeInstance: FixtureInstance = .cloudProduction,
        bridgeFactory: (@MainActor (AppInstance) async throws -> AppStateBridge)? = nil
    ) throws -> (AppRuntime, URL) {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinModeIsolation-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let configuration = AppComposition.makeFixtureConfigurationStore(
            dataDirectory: directory,
            activeInstance: activeInstance
        )
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        bridge.dataDirectory = directory
        let environment = AppEnvironment(
            appVersion: "0.1.0-test",
            dataDirectory: directory,
            scenario: .normal,
            clock: SystemClock(),
            uuid: UUID.init,
            configuration: configuration,
            activeInstance: configuration.activeInstance,
            usesFixtures: true,
            bridgeFactory: bridgeFactory ?? { _ in
                try AppStateBridge.scenario("sessions.multi-workspace")
            }
        )
        return (AppRuntime(environment: environment, bridge: bridge), directory)
    }

    private var invitationURL: URL {
        URL(string: InvitationParser.makeLink(
            accessURL: URL(string: "https://host.example")!,
            token: "token-1234",
            hostId: "host-a"
        ))!
    }

    @Test("manual pairing is a no-op while Cloud is active")
    func manualPairingNoOpInCloud() throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        #expect(runtime.activeInstance?.isStandalone == false)
        runtime.openManualPairing()
        #expect(runtime.router.presented == nil)
    }

    @Test("manual pairing still opens on a Standalone instance")
    func manualPairingOpensInStandalone() throws {
        let (runtime, directory) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: directory) }

        runtime.openManualPairing()
        #expect(runtime.router.presented == .invitation)
    }

    @Test("the welcome helper switches to Standalone before presenting pairing")
    func welcomeHelperSwitchesBeforePairing() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        #expect(runtime.activeInstance?.isStandalone == false)
        let opened = await runtime.openStandalonePairing()

        #expect(opened)
        #expect(runtime.activeInstance?.isStandalone == true)
        #expect(runtime.environment.configuration?.activeInstance.isStandalone == true)
        #expect(runtime.router.presented == .invitation)
    }

    @Test("a failed Standalone switch presents no pairing and keeps Cloud active")
    func failedSwitchDoesNotPresentPairing() async throws {
        let (runtime, directory) = try makeRuntime(bridgeFactory: { _ in
            throw SessionServiceError(.unavailable)
        })
        defer { try? FileManager.default.removeItem(at: directory) }

        let opened = await runtime.openStandalonePairing()

        #expect(!opened)
        #expect(runtime.standaloneSwitchError == .unavailable)
        #expect(runtime.activeInstance?.isStandalone == false)
        #expect(runtime.router.presented == nil)
    }

    @Test("a failed Standalone switch from a confirmed deep link records the error")
    func failedDeepLinkSwitchRecordsError() async throws {
        let (runtime, directory) = try makeRuntime(bridgeFactory: { _ in
            throw SessionServiceError(.unavailable)
        })
        defer { try? FileManager.default.removeItem(at: directory) }

        await runtime.handleOpenURL(invitationURL)
        #expect(runtime.isStandalonePairingPromptVisible)

        await runtime.confirmStandalonePairingLink()?.value

        #expect(runtime.standaloneSwitchError == .unavailable)
        #expect(runtime.activeInstance?.isStandalone == false)
        #expect(runtime.router.presented == nil)
    }

    @Test("a second Standalone pairing request during the switch raises no stale error")
    func concurrentStandalonePairingRaisesNoStaleError() async throws {
        let gate = SwitchGate()
        let (runtime, directory) = try makeRuntime(bridgeFactory: { _ in
            await gate.wait()
            return try AppStateBridge.scenario("sessions.multi-workspace")
        })
        defer { try? FileManager.default.removeItem(at: directory) }

        let first = Task { await runtime.openStandalonePairing() }
        var spins = 0
        while !gate.isWaiting && spins < 200 {
            spins += 1
            await Task.yield()
        }
        #expect(gate.isWaiting)

        let second = await runtime.openStandalonePairing()
        #expect(!second)

        gate.release()
        #expect(await first.value)
        #expect(runtime.standaloneSwitchError == nil)
        #expect(runtime.activeInstance?.isStandalone == true)
        #expect(runtime.router.presented == .invitation)
    }

    @Test("revocation during a Standalone switch cancels the pairing request")
    func revocationDuringStandaloneSwitchCancelsPairing() async throws {
        let gate = SwitchGate()
        let (runtime, directory) = try makeRuntime(bridgeFactory: { _ in
            await gate.wait()
            return try AppStateBridge.scenario("sessions.multi-workspace")
        })
        defer { try? FileManager.default.removeItem(at: directory) }

        let first = Task { await runtime.openStandalonePairing() }
        var spins = 0
        while !gate.isWaiting && spins < 200 {
            spins += 1
            await Task.yield()
        }
        #expect(gate.isWaiting)

        runtime.enterRevoked()
        gate.release()

        let opened = await first.value
        #expect(!opened)
        #expect(runtime.isRevoked)
        #expect(runtime.activeInstance?.isStandalone == false)
        #expect(runtime.router.presented == nil)
    }

    @Test("revocation during a pairing-link switch prevents forwarding the link")
    func revocationDuringPairingLinkSwitchDropsForwarding() async throws {
        let gate = SwitchGate()
        let (runtime, directory) = try makeRuntime(bridgeFactory: { _ in
            await gate.wait()
            return try AppStateBridge.scenario("sessions.multi-workspace")
        })
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.handleOpenURL(invitationURL)
        #expect(runtime.isStandalonePairingPromptVisible)

        let confirmation = runtime.confirmStandalonePairingLink()
        var spins = 0
        while !gate.isWaiting && spins < 200 {
            spins += 1
            await Task.yield()
        }
        #expect(gate.isWaiting)

        runtime.enterRevoked()
        gate.release()
        await confirmation?.value

        #expect(runtime.isRevoked)
        #expect(runtime.activeInstance?.isStandalone == false)
        #expect(runtime.router.presented == nil)
        #expect(runtime.pairing.invitationText.isEmpty)
    }

    @Test("non-pairing deep links are ignored without prompting to switch or opening pairing")
    func nonPairingDeepLinksAreIgnored() async throws {
        let unrelatedLinks = [
            URL(string: "whalerein://session/abc")!,
            URL(string: "https://example.com/sessions/abc")!,
        ]

        let (cloudRuntime, cloudDir) = try makeRuntime(activeInstance: .cloudProduction)
        defer { try? FileManager.default.removeItem(at: cloudDir) }
        for url in unrelatedLinks {
            await cloudRuntime.handleOpenURL(url)
            #expect(!cloudRuntime.isStandalonePairingPromptVisible)
            #expect(cloudRuntime.pendingStandalonePairingURL == nil)
            #expect(cloudRuntime.router.presented == nil)
        }

        let (standaloneRuntime, standaloneDir) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: standaloneDir) }
        for url in unrelatedLinks {
            await standaloneRuntime.handleOpenURL(url)
            #expect(standaloneRuntime.router.presented == nil)
            #expect(standaloneRuntime.pairing.invitationText.isEmpty)
        }
    }

    @Test("a malformed pairing route still prompts in Cloud so the parse error stays reachable")
    func malformedPairingRouteStillPromptsInCloud() async throws {
        let (runtime, directory) = try makeRuntime(activeInstance: .cloudProduction)
        defer { try? FileManager.default.removeItem(at: directory) }
        let malformedPairingURL = URL(string: "whalerein://pair?token=short")!

        await runtime.handleOpenURL(malformedPairingURL)

        #expect(runtime.isStandalonePairingPromptVisible)
        #expect(runtime.pendingStandalonePairingURL == malformedPairingURL)
    }

    @Test("a device reset on Cloud returns to the Cloud root, not invitation pairing")
    func cloudDeviceResetDoesNotPreferInvitation() throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        runtime.deviceDidReset()

        #expect(runtime.activeInstance?.isStandalone == false)
        #expect(!runtime.prefersInvitationAfterDeviceReset)
    }

    @Test("an unpaired Standalone instance keeps the inline invitation and presents no second sheet")
    func unpairedStandaloneDoesNotDoublePresent() async throws {
        // Core's scenario and fixture bridges are always paired, so the
        // unpaired presentation state is the shell flag that `launchRestore`
        // normally derives from the bridge.
        let (runtime, directory) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: directory) }
        runtime.isPaired = false
        runtime.didFinishLaunchRestore = true

        let opened = await runtime.openStandalonePairing()

        #expect(opened)
        #expect(runtime.activeInstance?.isStandalone == true)
        #expect(runtime.router.presented == nil)
    }

    @Test("an unpaired Standalone deep link reaches pairing without presenting a sheet")
    func unpairedStandaloneDeepLinkForwardsWithoutSheet() async throws {
        let (runtime, directory) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: directory) }
        runtime.isPaired = false
        runtime.didFinishLaunchRestore = true

        await runtime.handleOpenURL(invitationURL)

        #expect(runtime.router.presented == nil)
        #expect(runtime.pairing.invitationText == invitationURL.absoluteString)
    }

    @Test("a Standalone deep link delivered before restore still presents pairing")
    func coldStartStandaloneDeepLinkStillPresents() async throws {
        let (runtime, directory) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: directory) }
        // The root is still the restore spinner, so the inline invitation is not
        // on screen yet; the link must not be dropped.
        runtime.isPaired = false
        runtime.didFinishLaunchRestore = false

        await runtime.handleOpenURL(invitationURL)

        #expect(runtime.router.presented == .invitation)
        #expect(runtime.pairing.invitationText == invitationURL.absoluteString)
    }

    @Test("confirming the prompt on an unpaired Standalone lands inline without a second sheet")
    func confirmIntoUnpairedStandaloneKeepsInlineOnly() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.handleOpenURL(invitationURL)
        _ = await runtime.switchInstance(id: "standalone")
        runtime.isPaired = false

        await runtime.confirmStandalonePairingLink()?.value

        #expect(runtime.activeInstance?.isStandalone == true)
        #expect(!runtime.isPaired)
        #expect(runtime.router.presented == nil)
        #expect(runtime.pairing.invitationText == invitationURL.absoluteString)
    }

    @Test("dismissing the switch prompt clears the pending link without switching")
    func dismissingPromptClearsPendingLink() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.handleOpenURL(invitationURL)

        runtime.setStandalonePairingPromptVisible(false)

        #expect(runtime.pendingStandalonePairingURL == nil)
        #expect(!runtime.isStandalonePairingPromptVisible)
        #expect(runtime.activeInstance?.isStandalone == false)
    }

    @Test("a pairing deep link is ignored while the runtime is revoked")
    func pairingDeepLinkIgnoredWhileRevoked() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        runtime.enterRevoked()

        await runtime.handleOpenURL(invitationURL)

        #expect(!runtime.isStandalonePairingPromptVisible)
        #expect(runtime.pendingStandalonePairingURL == nil)
        #expect(runtime.router.presented == nil)
        #expect(runtime.isRevoked)
    }

    @Test("entering revocation clears an existing Standalone pairing prompt")
    func revocationClearsExistingPairingPrompt() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.handleOpenURL(invitationURL)
        #expect(runtime.isStandalonePairingPromptVisible)

        runtime.enterRevoked()

        #expect(!runtime.isStandalonePairingPromptVisible)
        #expect(runtime.pendingStandalonePairingURL == nil)
        #expect(runtime.confirmStandalonePairingLink() == nil)
    }

    @Test("manual pairing does nothing while the runtime is revoked")
    func manualPairingIgnoredWhileRevoked() throws {
        let (runtime, directory) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: directory) }
        runtime.enterRevoked()

        runtime.openManualPairing()

        #expect(runtime.router.presented == nil)
        #expect(runtime.isRevoked)
    }

    @Test("the welcome pairing helper does not switch while revoked")
    func welcomePairingHelperIgnoredWhileRevoked() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        runtime.enterRevoked()

        let opened = await runtime.openStandalonePairing()

        #expect(!opened)
        #expect(runtime.activeInstance?.isStandalone == false)
        #expect(runtime.router.presented == nil)
    }

    @Test("a device reset on Standalone still prefers invitation pairing")
    func standaloneDeviceResetPrefersInvitation() throws {
        let (runtime, directory) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: directory) }

        runtime.deviceDidReset()

        #expect(runtime.activeInstance?.isStandalone == true)
        #expect(runtime.prefersInvitationAfterDeviceReset)
    }

    @Test("revocation repair is a no-op on Cloud and leaves Cloud active")
    func cloudRevocationRepairIsNoOp() throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        runtime.rootState = .revoked

        runtime.beginRepairAfterRevocation()

        #expect(runtime.isRevoked)
        #expect(!runtime.prefersInvitationAfterDeviceReset)
        #expect(runtime.activeInstance?.isStandalone == false)
    }

    @Test("revocation repair still opens invitation pairing on Standalone")
    func standaloneRevocationRepairPrefersInvitation() throws {
        let (runtime, directory) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: directory) }
        runtime.rootState = .revoked

        runtime.beginRepairAfterRevocation()

        #expect(!runtime.isRevoked)
        #expect(runtime.prefersInvitationAfterDeviceReset)
    }

    @Test("a Standalone pairing link in Cloud stores the URL and prompts without presenting")
    func cloudDeepLinkPromptsInsteadOfPresenting() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        await runtime.handleOpenURL(invitationURL)

        #expect(runtime.router.presented == nil)
        #expect(runtime.pendingStandalonePairingURL == invitationURL)
        #expect(runtime.isStandalonePairingPromptVisible)
        #expect(runtime.pairing.invitationText.isEmpty)
    }

    @Test("confirming the prompt switches, presents pairing and forwards the link")
    func confirmSwitchesAndForwardsLink() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.handleOpenURL(invitationURL)

        await runtime.confirmStandalonePairingLink()?.value

        #expect(runtime.activeInstance?.isStandalone == true)
        #expect(runtime.router.presented == .invitation)
        #expect(runtime.pairing.invitationText == invitationURL.absoluteString)
        #expect(runtime.pendingStandalonePairingURL == nil)
        #expect(!runtime.isStandalonePairingPromptVisible)
    }

    @Test("cancelling the prompt discards the link and stays in Cloud")
    func cancelStaysInCloud() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.handleOpenURL(invitationURL)

        runtime.cancelStandalonePairingLink()

        #expect(runtime.activeInstance?.isStandalone == false)
        #expect(runtime.router.presented == nil)
        #expect(runtime.pendingStandalonePairingURL == nil)
        #expect(!runtime.isStandalonePairingPromptVisible)
        #expect(runtime.pairing.invitationText.isEmpty)
    }

    @Test("a Standalone instance still presents and forwards a pairing link directly")
    func standaloneDeepLinkStillPairs() async throws {
        let (runtime, directory) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: directory) }

        await runtime.handleOpenURL(invitationURL)

        #expect(runtime.router.presented == .invitation)
        #expect(runtime.pairing.invitationText == invitationURL.absoluteString)
        #expect(runtime.pendingStandalonePairingURL == nil)
    }

    @Test("the invitation route cannot be presented while Cloud is active")
    func invitationRouteGuardedInCloud() throws {
        let (cloudRuntime, cloudDirectory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: cloudDirectory) }
        cloudRuntime.router.present(.invitation)
        #expect(!RootView(runtime: cloudRuntime).canPresentRootSheet(.invitation))

        let (standaloneRuntime, standaloneDirectory) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: standaloneDirectory) }
        standaloneRuntime.router.present(.invitation)
        #expect(RootView(runtime: standaloneRuntime).canPresentRootSheet(.invitation))
    }

    @Test("Cloud view gating removes every invitation pairing entry point")
    func cloudViewsHideInvitationEntryPoints() throws {
        let toolbar = try source("Views/SessionListView+Toolbar.swift")
        #expect(toolbar.contains("if let onAddHost"), "Host switcher add-host section must be optional")

        let settings = try source("Views/SettingsView.swift")
        #expect(settings.contains("let onAddHost: (() -> Void)?"))
        #expect(settings.contains("if let onAddHost"))
        #expect(settings.contains("settingsConnectedComputersCloudFooter"))
        let standaloneGate = try #require(
            settings.range(of: "if isStandalone"),
            "Settings device management must be gated on Standalone"
        )
        let deviceManagement = try #require(
            settings.range(of: "SettingsDeviceManagementView(settings: settings)"),
            "Settings device management page must still exist"
        )
        #expect(
            standaloneGate.lowerBound < deviceManagement.lowerBound,
            "Device management must render inside the `if isStandalone` gate"
        )

        let directory = try source("Views/CloudDirectoryView.swift")
        #expect(!directory.contains("onPairSelfHosted"), "Cloud directory must not offer pairing")
        #expect(!directory.contains("cloud.directory.pairSelfHosted"))

        let rootChrome = try source("Views/RootChromeViews.swift")
        #expect(rootChrome.contains("L10n.hostsEmptyCloud"), "Cloud no-Host empty state must use the account guidance")

        let root = try source("Views/RootView.swift")
        #expect(
            root.contains("onAddHost: app.activeInstance?.isStandalone == true ? { app.openManualPairing() } : nil"),
            "RootView must pass the add-host closure only for a Standalone instance"
        )
        #expect(root.contains("Task { await app.openStandalonePairing() }"))

        let modal = try source("Views/RootView+Modal.swift")
        #expect(modal.contains("runtime.confirmStandalonePairingLink()"))
        #expect(modal.contains("runtime.cancelStandalonePairingLink()"))
    }
}
