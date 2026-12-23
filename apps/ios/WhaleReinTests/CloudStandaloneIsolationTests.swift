// Mode isolation between Cloud and Standalone.
//
// The Cloud welcome "connect self-hosted" action and a `whalerein://pair` deep
// link enter one pairing container. On Cloud that container holds a temporary
// in-memory Standalone bridge and never changes the persisted active instance;
// back/cancel/revocation destroy it and return to Cloud. Only a completed Core
// pairing activates Standalone.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Cloud/Standalone mode isolation")
@MainActor
struct CloudStandaloneIsolationTests {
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

    private func appFileExists(_ relativePath: String) throws -> Bool {
        let root = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        return FileManager.default.fileExists(atPath: root.appendingPathComponent(relativePath).path)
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

    private func waitUntil(
        timeout: Duration = .seconds(5),
        _ condition: @MainActor () -> Bool
    ) async -> Bool {
        let deadline = ContinuousClock.now + timeout
        while ContinuousClock.now < deadline {
            if condition() { return true }
            try? await Task.sleep(for: .milliseconds(10))
        }
        return condition()
    }

    private var invitationURL: URL {
        URL(string: InvitationParser.makeLink(
            accessURL: URL(string: "https://host.example")!,
            token: "token-1234",
            hostId: "host-a"
        ))!
    }

    private var malformedPairingURL: URL {
        URL(string: "whalerein://pair?token=short")!
    }

    // MARK: - Entry points

    @Test("manual pairing is a no-op while Cloud is active")
    func manualPairingNoOpInCloud() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        #expect(runtime.activeInstance?.isStandalone == false)
        runtime.openManualPairing()
        #expect(!(await waitUntil { runtime.presentation.showsStandalonePairing }))
        #expect(runtime.router.presented == nil)
    }

    @Test("a paired Standalone instance opens the pairing container for another computer")
    func manualPairingOpensContainerInStandalone() async throws {
        let (runtime, directory) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: directory) }

        runtime.openManualPairing()

        #expect(await waitUntil { runtime.presentation.showsStandalonePairing })
        #expect(runtime.standaloneFlowSession?.isTemporary == false, "the active bridge is reused")
        #expect(runtime.router.presented == nil)
    }

    @Test("the Cloud welcome action opens the container without switching instances")
    func welcomeHelperOpensContainerWithoutSwitching() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        let code = await runtime.beginStandalonePairingFlow()

        #expect(code == nil)
        #expect(runtime.standaloneFlowSession?.isTemporary == true)
        #expect(runtime.presentation.showsStandalonePairing)
        #expect(runtime.activeInstance?.id == "cloud-production")
        #expect(runtime.environment.configuration?.activeInstance.id == "cloud-production")
        #expect(runtime.router.presented == nil, "the flow replaces the invitation sheet")
    }

    @Test("a failed temporary bridge keeps Cloud active and presents nothing")
    func failedTemporaryBridgeKeepsCloud() async throws {
        let (runtime, directory) = try makeRuntime(bridgeFactory: { _ in
            throw SessionServiceError(.unavailable)
        })
        defer { try? FileManager.default.removeItem(at: directory) }

        let code = await runtime.beginStandalonePairingFlow()

        #expect(code == .unavailable)
        #expect(runtime.standaloneFlowSession == nil)
        #expect(!runtime.presentation.showsStandalonePairing)
        #expect(runtime.activeInstance?.isStandalone == false)
        #expect(runtime.environment.configuration?.activeInstance.id == "cloud-production")
    }

    @Test("a second entry request reuses the open container")
    func secondRequestReusesContainer() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        #expect(await runtime.beginStandalonePairingFlow() == nil)
        let first = try #require(runtime.standaloneFlowSession)

        #expect(await runtime.beginStandalonePairingFlow() == nil)

        #expect(runtime.standaloneFlowSession === first)
        #expect(runtime.activeInstance?.id == "cloud-production")
    }

    // MARK: - Deep links

    @Test("non-pairing deep links are ignored without opening the container")
    func nonPairingDeepLinksAreIgnored() async throws {
        let unrelatedLinks = [
            URL(string: "whalerein://session/abc")!,
            URL(string: "https://example.com/sessions/abc")!,
        ]

        let (cloudRuntime, cloudDir) = try makeRuntime(activeInstance: .cloudProduction)
        defer { try? FileManager.default.removeItem(at: cloudDir) }
        for url in unrelatedLinks {
            await cloudRuntime.handleOpenURL(url)
            #expect(cloudRuntime.standaloneFlowSession == nil)
            #expect(!cloudRuntime.presentation.showsStandalonePairing)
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

    @Test("a Cloud deep link opens the container without switching and stays Cloud")
    func cloudDeepLinkOpensContainerWithoutSwitching() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        await runtime.handleOpenURL(invitationURL)

        let session = try #require(runtime.standaloneFlowSession)
        #expect(session.isTemporary)
        #expect(runtime.presentation.showsStandalonePairing)
        #expect(runtime.activeInstance?.id == "cloud-production")
        #expect(runtime.environment.configuration?.activeInstance.id == "cloud-production")
        #expect(runtime.router.presented == nil)
    }

    @Test("a malformed pairing link opens the container with an inline error")
    func malformedPairingLinkShowsInlineError() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        await runtime.handleOpenURL(malformedPairingURL)

        let session = try #require(runtime.standaloneFlowSession)
        #expect(session.model.flowErrorKey != nil)
        #expect(runtime.activeInstance?.id == "cloud-production")
    }

    @Test("a Standalone instance forwards a link to the inline invitation")
    func unpairedStandaloneDeepLinkForwardsWithoutSheet() async throws {
        let (runtime, directory) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: directory) }
        runtime.isPaired = false
        runtime.didFinishLaunchRestore = true

        await runtime.handleOpenURL(invitationURL)

        #expect(runtime.router.presented == nil)
        #expect(runtime.pairing.invitationText == invitationURL.absoluteString)
        #expect(runtime.standaloneFlowSession == nil)
    }

    @Test("a Standalone deep link delivered before restore still presents pairing")
    func coldStartStandaloneDeepLinkStillPresents() async throws {
        let (runtime, directory) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: directory) }
        runtime.isPaired = false
        runtime.didFinishLaunchRestore = false

        await runtime.handleOpenURL(invitationURL)

        #expect(runtime.router.presented == .invitation)
        #expect(runtime.pairing.invitationText == invitationURL.absoluteString)
    }

    @Test("a paired Standalone deep link opens the container")
    func pairedStandaloneDeepLinkOpensContainer() async throws {
        let (runtime, directory) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: directory) }

        await runtime.handleOpenURL(invitationURL)

        let session = try #require(runtime.standaloneFlowSession)
        #expect(session.isTemporary == false)
        #expect(runtime.presentation.showsStandalonePairing)
        #expect(runtime.activeInstance?.id == "standalone")
    }

    @Test("cancelling the container returns to Cloud cleanly")
    func cancellingContainerReturnsToCloud() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.handleOpenURL(invitationURL)
        #expect(runtime.standaloneFlowSession != nil)

        await runtime.cancelStandalonePairingFlow()

        #expect(runtime.standaloneFlowSession == nil)
        #expect(!runtime.presentation.showsStandalonePairing)
        #expect(runtime.activeInstance?.id == "cloud-production")
        #expect(runtime.environment.configuration?.activeInstance.id == "cloud-production")
        #expect(runtime.router.presented == nil)
    }

    // MARK: - Identity transitions

    @Test("a pairing deep link is ignored while the runtime is revoked")
    func pairingDeepLinkIgnoredWhileRevoked() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        runtime.enterRevoked()

        await runtime.handleOpenURL(invitationURL)

        #expect(runtime.standaloneFlowSession == nil)
        #expect(!runtime.presentation.showsStandalonePairing)
        #expect(runtime.router.presented == nil)
        #expect(runtime.isRevoked)
    }

    @Test("revocation clears an open pairing container")
    func revocationClearsOpenContainer() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        #expect(await runtime.beginStandalonePairingFlow() == nil)
        #expect(runtime.standaloneFlowSession != nil)

        runtime.enterRevoked()

        #expect(runtime.standaloneFlowSession == nil)
        #expect(!runtime.presentation.showsStandalonePairing)
        #expect(runtime.activeInstance?.id == "cloud-production")
    }

    @Test("manual pairing does nothing while the runtime is revoked")
    func manualPairingIgnoredWhileRevoked() async throws {
        let (runtime, directory) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: directory) }
        runtime.enterRevoked()

        runtime.openManualPairing()

        #expect(!(await waitUntil { runtime.presentation.showsStandalonePairing }))
        #expect(runtime.router.presented == nil)
        #expect(runtime.isRevoked)
    }

    @Test("the welcome pairing helper does not open a container while revoked")
    func welcomePairingHelperIgnoredWhileRevoked() async throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        runtime.enterRevoked()

        let code = await runtime.beginStandalonePairingFlow()

        #expect(code == .unavailable)
        #expect(runtime.standaloneFlowSession == nil)
        #expect(runtime.activeInstance?.isStandalone == false)
        #expect(runtime.router.presented == nil)
    }

    @Test("a device reset on Cloud returns to the Cloud root, not invitation pairing")
    func cloudDeviceResetDoesNotPreferInvitation() throws {
        let (runtime, directory) = try makeRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        runtime.deviceDidReset()

        #expect(runtime.activeInstance?.isStandalone == false)
        #expect(!runtime.prefersInvitationAfterDeviceReset)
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

    @Test("an unpaired Standalone instance keeps the inline invitation")
    func unpairedStandaloneKeepsInlineInvitation() throws {
        let (runtime, directory) = try makeRuntime(activeInstance: .standalone)
        defer { try? FileManager.default.removeItem(at: directory) }
        runtime.isPaired = false
        runtime.didFinishLaunchRestore = true

        runtime.openManualPairing()

        #expect(runtime.router.presented == .invitation)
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

    // MARK: - Source guards

    @Test("the temp-bridge flow and the single-alert split are encoded in the sources")
    func flowAndAlertContractSources() throws {
        let runtimeSources = try source("App/AppRuntime+Standalone.swift")
        #expect(runtimeSources.contains("config.prepare(instanceID:"))
        #expect(
            !runtimeSources.contains("config.activate("),
            "the temporary flow must never write active_instance itself"
        )
        #expect(runtimeSources.contains("commitTemporaryStandalonePairing"))
        #expect(runtimeSources.contains("switchInstance(id: session.instanceId"))

        let shell = try source("App/AppRuntime+Shell.swift")
        let prepare = try #require(shell.range(of: "config.prepare(instanceID: id)"))
        let makeBridge = try #require(shell.range(of: "environment.makeBridge(for: target)"))
        let activate = try #require(shell.range(of: "config.activate(id: id)"))
        #expect(
            prepare.lowerBound < makeBridge.lowerBound,
            "switchInstance must materialize the target before opening the bridge"
        )
        #expect(
            makeBridge.lowerBound < activate.lowerBound,
            "switchInstance must persist the selection only after a usable bridge exists"
        )

        let modal = try source("Views/RootView+Modal.swift")
        #expect(modal.contains("struct StandalonePairingSheetModifier: ViewModifier"))
        #expect(modal.contains("runtime.cancelStandalonePairingFlow()"))
        #expect(
            modal.components(separatedBy: ".alert(").count - 1 == 1,
            "RootView+Modal must attach exactly one alert (the stacked prompt alert is gone)"
        )

        let flow = try source("Views/StandalonePairingFlowView.swift")
        #expect(flow.contains("QRCodeScannerView("))
        #expect(flow.contains("StandalonePairingCADrawer("))
        #expect(flow.contains("PairingConfirmationView("))
        #expect(flow.contains("standalone.clipboardPill") == false)
        let chrome = try source("Views/StandalonePairingChrome.swift")
        #expect(chrome.contains("standalone.clipboardPill"))

        let model = try source("Presentation/StandalonePairingFlowModel.swift")
        #expect(model.contains("pairingPreflight(uri:"))
        #expect(model.contains("if code == .tlsUntrusted"))
        #expect(model.contains("drawer = .ca"))

        let confirmation = try source("Views/PairingConfirmationView.swift")
        #expect(confirmation.contains("preflight.isInsecureHttp"))
        #expect(confirmation.contains("pairing.insecureHttpWarning"))
        #expect(confirmation.contains("standalonePairingServerOriginLabel"))
    }

    @Test("Cloud view gating keeps invitation pairing out of the Cloud surfaces")
    func cloudViewsHideInvitationEntryPoints() throws {
        let toolbar = try source("Views/SessionListView+Toolbar.swift")
        #expect(toolbar.contains("if let onAddHost"), "Host switcher add-host section must be optional")

        let settings = try source("Views/SettingsView.swift")
        #expect(settings.contains("let standaloneHosts: StandaloneHostsModel"))
        #expect(settings.contains("SettingsStandaloneHostsView("))
        #expect(settings.contains("if isStandalone"))
        #expect(settings.contains("settingsConnectedComputersCloudFooter"))
        let standaloneGate = try #require(
            settings.range(of: "if isStandalone"),
            "Settings self-hosted hosts must be gated on Standalone"
        )
        let deviceManagement = try #require(
            settings.range(of: "SettingsDeviceManagementView(settings: settings)"),
            "Settings device management page must still exist"
        )
        #expect(
            standaloneGate.lowerBound < deviceManagement.lowerBound,
            "Device management must render inside the `if isStandalone` gate"
        )

        let hostsPage = try source("Views/SettingsStandaloneHostsView.swift")
        #expect(hostsPage.contains("StandaloneHostDetailView("))
        #expect(hostsPage.contains("settings.standaloneHosts.noPush"))

        let detailPage = try source("Views/StandaloneHostDetailView.swift")
        #expect(detailPage.contains("settings.standaloneHosts.remove"))
        #expect(detailPage.contains("model.performRemoval()"))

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
        #expect(root.contains("app.openStandalonePairingFlow()"))
        #expect(root.contains("standaloneHosts: app.standaloneHosts"))
        #expect(root.contains(".modifier(StandalonePairingSheetModifier(runtime: runtime))"))
    }

    @Test("permissions and their localized usage strings exist in both channels")
    func permissionsAndLocalizedUsageStrings() throws {
        for plist in ["Config/WhaleRein-Info.plist", "Config/WhaleRein-Debug-Info.plist"] {
            let root = try #require(Self.appSourceRoot())
                .deletingLastPathComponent()
            let text = try String(contentsOf: root.appendingPathComponent(plist), encoding: .utf8)
            #expect(text.contains("NSCameraUsageDescription"), "\(plist) missing camera usage string")
            #expect(
                text.contains("NSLocalNetworkUsageDescription"),
                "\(plist) missing local-network usage string"
            )
        }

        let infoCatalogExists = try appFileExists("Resources/InfoPlist.xcstrings")
        #expect(infoCatalogExists)
        let catalog = try source("Resources/InfoPlist.xcstrings")
        for key in ["NSCameraUsageDescription", "NSLocalNetworkUsageDescription"] {
            #expect(catalog.contains(key), "InfoPlist.xcstrings missing \(key)")
        }
        #expect(catalog.contains("zh-Hans"))
        #expect(catalog.contains("en"))
    }

    @Test("new standalone pairing strings are translated in both languages")
    func standaloneStringsAreTranslated() throws {
        let root = try #require(Self.appSourceRoot())
        let data = try Data(contentsOf: root.appendingPathComponent("Resources/Localizable.xcstrings"))
        let json = try #require(
            try JSONSerialization.jsonObject(with: data) as? [String: Any]
        )
        let strings = try #require(json["strings"] as? [String: Any])
        let keys: [L10nKey] = [
            .standalonePairingTitle,
            .standalonePairingCameraDeniedTitle,
            .standalonePairingOpenSettings,
            .standalonePairingActionPaste,
            .standalonePairingActionCA,
            .standalonePairingInsecureHttpTitle,
            .standalonePairingServerMismatchTitle,
            .standalonePairingCompleted,
            .standalonePairingClipboardPill,
            .settingsStandaloneHostsTitle,
            .settingsStandaloneHostsRemove,
            .settingsStandaloneHostsNoPushNote,
            .errorTlsUntrusted,
            .errorLocalNetworkDenied,
            .errorServerMismatch,
            .errorInsecureDowngrade,
        ]
        var missing: [String] = []
        for key in keys {
            guard let entry = strings[key.rawValue] as? [String: Any] else {
                missing.append("\(key.rawValue) [entry]")
                continue
            }
            let localizations = entry["localizations"] as? [String: Any] ?? [:]
            for language in ["en", "zh-Hans"] {
                let unit = (localizations[language] as? [String: Any])?["stringUnit"] as? [String: Any]
                let value = (unit?["value"] as? String ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
                if value.isEmpty {
                    missing.append("\(key.rawValue) [\(language)]")
                }
            }
        }
        #expect(missing.isEmpty, "Missing standalone pairing translations:\n\(missing.joined(separator: "\n"))")
    }
}
