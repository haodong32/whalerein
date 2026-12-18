// Thin iOS runtime root. Owns the active AppStateBridge, per-instance
// configuration, scene privacy shield, and the small native sheet models.
// All cross-platform business state lives in Core's `app_state` via AppStateBridge.

import Foundation
import Network
import Observation
import os
import WhaleReinMobile

enum RootEmptyReason: Equatable, Sendable {
    case noHosts
    case noSessions
}

enum RootState: Equatable, Sendable {
    case restoring
    case ready
    case empty(RootEmptyReason)
    case failed(AppErrorCode)
    case upgradeRequired(AppErrorCode)
}

@MainActor
@Observable
final class AppRuntime {
    struct ActiveConversation: Equatable, Hashable, Sendable {
        let hostId: String
        let sessionId: String
        let title: String
    }

    var environment: AppEnvironment
    let router: AppRouter
    let options: LaunchOptions
    var bridge: AppStateBridge?
    var activeInstance: AppInstance?
    var dataDirectory: URL
    var appLog: AppLog

    var pairing: PairingModel
    var diagnostics: DiagnosticsModel
    var settings: SettingsModel
    var cloudSignIn: CloudSignInModel?
    var accountSettings: AccountSettingsModel?

    /// Target for notification or URL deep-linking (APNs seam).
    enum SessionFocus: Equatable, Sendable {
        case approval(String)
        case question(String)
        case latest
    }

    enum DeepLinkTarget: Equatable, Sendable {
        case openSession(hostId: String, sessionId: String, focus: SessionFocus? = nil)
    }

    var pendingDeepLink: DeepLinkTarget?
    /// Standalone invitation link received while a Cloud instance is active.
    /// Held until the user confirms the switch prompt or cancels it.
    var pendingStandalonePairingURL: URL?
    var isStandalonePairingPromptVisible = false
    /// Surfaced when switching to Standalone from the Cloud welcome action or
    /// a confirmed pairing deep link fails.
    var standaloneSwitchError: AppErrorCode?
    var conversation: ActiveConversation?
    var rootState: RootState = .restoring
    var selectedHostId: String?
    var isPaired: Bool = false
    var isRevoked: Bool = false
    var isPrivacyShieldVisible: Bool = false
    var isOfflineCached: Bool = false
    var prefersInvitationAfterDeviceReset: Bool = false
    var reasoningVisible: Bool = false
    var defaultRunningDelivery: AppDeliveryChoice = .queue
    var defaultRunningDeliveryError: L10nKey?

    var activationGeneration: UInt64 = 0
    var scene = AppSceneLifecycle()
    @ObservationIgnored var sceneTransitionTask: Task<Void, Never>?
    var bootstrapError: AppErrorCode?
    var isSwitchingInstance = false
    var launchInterval: OSSignpostIntervalState?
    let fileManager: FileManager
    var didBootstrap = false
    var bootstrappingGeneration: UInt64?
    var didFinishLaunchRestore = false
    var scenePhase: AppScenePhase = .active
    @ObservationIgnored var pathMonitor: NWPathMonitor?
    @ObservationIgnored var lastNetworkPathSignature: String?

    #if ENABLE_DEV_TOOLS
    /// App-level replacement hook used when a fixture session must return to
    /// the live instance. Injected by the app entry point.
    @ObservationIgnored var exitFixtureHandler: ((Bool) async -> Void)?
    var hidesDeveloperStatus = false
    #endif

    #if DEBUG
    var scenarioTransitionFailed = false
    #endif

    init(
        environment: AppEnvironment,
        options: LaunchOptions = LaunchOptions(),
        bridge: AppStateBridge?,
        bootstrapError: AppErrorCode? = nil,
        router: AppRouter? = nil,
        appLog: AppLog = AppLog.shared,
        fileManager: FileManager = .default
    ) {
        self.environment = environment
        self.options = options
        self.bridge = bridge
        self.bootstrapError = bootstrapError
        self.activeInstance = environment.activeInstance
        self.dataDirectory = environment.dataDirectory
        self.router = router ?? AppRouter()
        self.appLog = appLog
        self.fileManager = fileManager
        self.isPaired = bridge?.shell?.auth == .paired
        self.selectedHostId = bridge?.shell?.lastSession?.hostId
            ?? bridge?.shell?.defaultHost
        self.reasoningVisible = environment.configuration?.configuration.reasoningVisible ?? false
        self.defaultRunningDelivery = environment.configuration?.defaultRunningDelivery ?? .queue

        self.pairing = PairingModel(bridge: bridge)
        self.diagnostics = DiagnosticsModel(
            bridge: bridge,
            appVersion: environment.appVersion,
            stagingDirectory: AppStorageLocations.diagnosticsStagingDirectory(
                in: environment.dataDirectory,
                instanceId: environment.activeInstance?.id
            )
        )
        self.settings = SettingsModel(
            bridge: bridge,
            appVersion: environment.appVersion,
            dataDirectory: environment.dataDirectory,
            isStaging: options.staging || environment.activeInstance?.environment == .staging,
            isFixtureBacked: environment.usesFixtures,
            onDeviceReset: {},
            appLog: appLog
        )
        self.accountSettings = bridge != nil ? AccountSettingsModel(bridge: bridge) : nil
        self.cloudSignIn = nil
        self.launchInterval = AppSignposts.beginLaunch()
        self.cloudSignIn = makeCloudSignIn(bridge: bridge, instance: environment.activeInstance)
        bridge?.selectedHostId = self.selectedHostId
        installCallbacks()
    }

    func installCallbacks() {
        let generation = activationGeneration
        pairing.onPaired = { [weak self] hostId in
            guard let self, self.activationGeneration == generation else { return }
            self.finishPairing(hostId: hostId)
        }
        settings.onDeviceReset = { [weak self] in
            guard let self, self.activationGeneration == generation else { return }
            self.deviceDidReset()
        }
        cloudSignIn?.onOpenHost = { [weak self] hostId in
            guard let self, self.activationGeneration == generation else { return }
            self.finishPairing(hostId: hostId)
        }
        cloudSignIn?.onSignedOut = { [weak self] in
            guard let self, self.activationGeneration == generation else { return }
            self.cloudDidSignOut()
        }
        accountSettings?.onSignedOut = { [weak self] pending in
            guard let self, self.activationGeneration == generation else { return }
            self.cloudSignIn?.markSignedOutLocally(pending: pending)
            self.cloudDidSignOut()
        }
    }

    deinit {
        pathMonitor?.cancel()
    }

    static func bootstrap(
        arguments: [String] = CommandLine.arguments,
        fileManager: FileManager = .default,
        dataDirectory: URL? = nil
    ) async -> AppRuntime? {
        let options = LaunchOptions(arguments: arguments)
        let appVersion = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "0.1.0"
        let rootDir = dataDirectory ?? AppStorageLocations.applicationSupportDirectory(fileManager: fileManager)
        let log = AppLog.live(appVersion: appVersion)
        AppLog.install(log)

        #if DEBUG
        let scenarioID: String? = {
            for (index, arg) in arguments.enumerated() {
                if arg == "-ui-scenario", index + 1 < arguments.count { return arguments[index + 1] }
                if arg.hasPrefix("-ui-scenario=") { return String(arg.dropFirst("-ui-scenario=".count)) }
            }
            return nil
        }()
        let scenario = scenarioID.flatMap { ScenarioCatalog.scenario(id: $0) } ?? .normal
        if scenario.id != Scenario.normal.id {
            let fixtureDir = (try? AppStorageLocations.makeFixtureDataDirectory(fileManager: fileManager)) ?? rootDir
            let config = AppComposition.makeFixtureConfigurationStore(dataDirectory: fixtureDir)
            let active = config.activeInstance
            let bridge = AppComposition.makeScenarioBridge(for: scenario)
            bridge?.dataDirectory = active.shellDirectory
            let env = AppEnvironment(
                appVersion: appVersion,
                dataDirectory: fixtureDir,
                scenario: scenario,
                clock: SystemClock(),
                uuid: UUID.init,
                configuration: config,
                activeInstance: active,
                usesFixtures: true,
                bridgeFactory: { _ in
                    guard let b = AppComposition.makeScenarioBridge(for: scenario) else {
                        throw SessionServiceError(.unavailable)
                    }
                    return b
                }
            )
            return AppRuntime(
                environment: env,
                options: options,
                bridge: bridge,
                appLog: log,
                fileManager: fileManager
            )
        }
        #else
        let scenario = Scenario.normal
        #endif

        let config: AppConfigurationStore?
        var bootstrapError: AppErrorCode?
        do {
            config = try AppComposition.makeConfigurationStore(dataDirectory: rootDir)
        } catch {
            bootstrapError = error.appErrorCode
            log.log(
                .error,
                .runtime,
                "app.configuration.failed",
                fields: ["stage": "bootstrap", "code": error.appErrorCode.rawValue]
            )
            config = nil
        }
        let active = config?.activeInstance
        let diagnosticSink = CoreDiagnosticBridge(log: log)
        var bridge: AppStateBridge?
        if let active {
            do {
                bridge = try await AppComposition.makeLiveBridge(
                    for: active,
                    options: options,
                    diagnosticSink: diagnosticSink
                )
            } catch {
                bootstrapError = error.appErrorCode
                log.log(
                    .error,
                    .runtime,
                    "app.bridge.failed",
                    fields: ["stage": "bootstrap", "code": error.appErrorCode.rawValue]
                )
            }
        }
        let env = AppEnvironment(
            appVersion: appVersion,
            dataDirectory: rootDir,
            scenario: scenario,
            clock: SystemClock(),
            uuid: UUID.init,
            configuration: config,
            activeInstance: active,
            usesFixtures: false,
            bridgeFactory: { instance in
                try await AppComposition.makeLiveBridge(
                    for: instance,
                    options: options,
                    diagnosticSink: diagnosticSink
                )
            }
        )
        let runtime = AppRuntime(
            environment: env,
            options: options,
            bridge: bridge,
            bootstrapError: bootstrapError,
            appLog: log,
            fileManager: fileManager
        )
        runtime.startNetworkPathMonitor()
        return runtime
    }

    var serviceSelectionContext: ServiceSelectionContext {
        ServiceSelectionContext(
            configuration: environment.configuration,
            activeInstance: activeInstance,
            actions: ServiceSelectionActions(
                switchToService: { [weak self] option in
                    await self?.switchToService(option) ?? .unavailable
                },
                enableLocal: { [weak self] pem in
                    await self?.enableLocal(pem: pem)
                },
                removeLocalCA: { [weak self] in
                    await self?.removeLocalCA()
                }
            ),
            retryConfiguration: { [weak self] in
                await self?.retryConfiguration() ?? false
            },
            isFixture: environment.usesFixtures,
            exitFixture: {
                #if DEBUG
                { [weak self] in await self?.exitFixture() }
                #else
                nil
                #endif
            }()
        )
    }
}
