// Thin iOS runtime root. Owns the active AppStateBridge, per-instance
// configuration, scene privacy shield, and the small native sheet models.
// All cross-platform business state lives in Core's `app_state` via AppStateBridge.

import Foundation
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
    var preferences: PreferencesStore
    var activeInstance: AppInstance?
    var dataDirectory: URL
    var appLog: AppLog

    var pairing: PairingModel
    var diagnostics: DiagnosticsModel
    var settings: SettingsModel
    var cloudSignIn: CloudSignInModel?
    var accountSettings: AccountSettingsModel?

    var conversation: ActiveConversation?
    var rootState: RootState = .restoring
    var selectedHostId: String?
    var isPaired: Bool = false
    var isRevoked: Bool = false
    var isPrivacyShieldVisible: Bool = false
    var isOfflineCached: Bool = false
    var prefersInvitationAfterDeviceReset: Bool = false
    var reasoningVisible: Bool = false

    var activationGeneration: UInt64 = 0
    var isSwitchingInstance = false
    var launchInterval: OSSignpostIntervalState?
    let fileManager: FileManager
    var didBootstrap = false
    var isBootstrapping = false
    var scenePhase: AppScenePhase = .active

    #if DEBUG
    var scenarioTransitionFailed = false
    var hidesDeveloperStatus = false
    #endif

    init(
        environment: AppEnvironment,
        options: LaunchOptions = LaunchOptions(),
        bridge: AppStateBridge?,
        preferences: PreferencesStore,
        router: AppRouter? = nil,
        appLog: AppLog = AppLog.shared,
        fileManager: FileManager = .default
    ) {
        self.environment = environment
        self.options = options
        self.bridge = bridge
        self.preferences = preferences
        self.activeInstance = environment.activeInstance
        self.dataDirectory = environment.dataDirectory
        self.router = router ?? AppRouter()
        self.appLog = appLog
        self.fileManager = fileManager
        self.isPaired = preferences.value.paired
        self.selectedHostId = preferences.value.lastHostId
        bridge?.selectedHostId = preferences.value.lastHostId
        self.reasoningVisible = environment.configuration?.configuration.reasoningVisible ?? false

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
            preferences: preferences,
            dataDirectory: environment.dataDirectory,
            isStaging: options.staging || environment.activeInstance?.environment == .staging,
            isFixtureBacked: environment.usesFixtures,
            onDeviceReset: {},
            appLog: appLog
        )
        self.accountSettings = bridge != nil ? AccountSettingsModel(bridge: bridge) : nil
        if let bridge, environment.activeInstance?.service == .cloud {
            self.cloudSignIn = CloudSignInModel(
                service: bridge,
                fence: CloudSignInFence(
                    instanceId: environment.activeInstance?.id ?? "cloud",
                    activationGeneration: 0
                ),
                fenceIsCurrent: { true }
            )
        } else {
            self.cloudSignIn = nil
        }
        self.launchInterval = AppSignposts.beginLaunch()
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
            self.deviceDidReset()
        }
        accountSettings?.onSignedOut = { [weak self] in
            guard let self, self.activationGeneration == generation else { return }
            self.deviceDidReset()
        }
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
            let prefsDir = AppStorageLocations.shellPreferencesDirectory(
                for: active,
                rootDirectory: fixtureDir,
                fileManager: fileManager
            )
            let prefs = PreferencesStore(directory: prefsDir, fileManager: fileManager)
            if scenario.fixture.initiallyPaired {
                prefs.update { $0.paired = true }
            }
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
                },
                preferencesFactory: { _, _ in prefs }
            )
            return AppRuntime(
                environment: env,
                options: options,
                bridge: bridge,
                preferences: prefs,
                appLog: log,
                fileManager: fileManager
            )
        }
        #else
        let scenario = Scenario.normal
        #endif

        let config: AppConfigurationStore?
        do {
            config = try AppComposition.makeConfigurationStore(dataDirectory: rootDir)
        } catch {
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
                log.log(
                    .error,
                    .runtime,
                    "app.bridge.failed",
                    fields: ["stage": "bootstrap", "code": error.appErrorCode.rawValue]
                )
            }
        }
        let prefsDir = AppStorageLocations.shellPreferencesDirectory(
            for: active,
            rootDirectory: rootDir,
            fileManager: fileManager
        )
        let prefs = PreferencesStore(directory: prefsDir, fileManager: fileManager)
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
            },
            preferencesFactory: { instanceId, fallback in
                let target = config?.instances.first(where: { $0.id == instanceId })
                let dir = target?.shellDirectory
                    ?? AppStorageLocations.instanceDirectory(
                        in: rootDir,
                        instanceId: instanceId.isEmpty ? fallback : instanceId
                    )
                try? fileManager.createDirectory(at: dir, withIntermediateDirectories: true)
                return PreferencesStore(directory: dir, fileManager: fileManager)
            }
        )
        return AppRuntime(
            environment: env,
            options: options,
            bridge: bridge,
            preferences: prefs,
            appLog: log,
            fileManager: fileManager
        )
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
                },
                importStandaloneCA: { [weak self] pem in
                    await self?.importStandaloneCA(pem)
                },
                removeStandaloneCA: { [weak self] in
                    await self?.removeStandaloneCA()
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
