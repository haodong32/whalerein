// Owns instance activation, the monotonic activation fence, scene transitions
// and the current runtime group. A switch tears the old group down before the
// new one is built, so a late event can never write into a replaced runtime.
//
// During the rewrite the legacy aggregator still builds the runtime group; it
// is deleted by task 6.1 once every screen has moved to a feature slice.

import Foundation
import Observation
import os
import WhaleReinMobile

@MainActor
@Observable
final class AppRuntime {
    private(set) var environment: AppEnvironment
    let router: AppRouter
    /// Temporary bridge to the pre-rewrite aggregator.
    private(set) var legacy: AppShellModel

    /// Monotonic fence. Every asynchronous result carries the generation it
    /// started under and is dropped when the runtime has moved on.
    private(set) var activationGeneration: UInt64 = 0
    private(set) var isTransitioning = false
    private var launchInterval: OSSignpostIntervalState?
    private var liveLog: AppLog?
    private let fileManager: FileManager
    #if DEBUG
    private var savedLiveGroup: RuntimeGroup?
    private var pendingRestorationSelection: (hostId: String?, sessionId: String?)?
    enum RestorationNotice: Equatable { case hostUnavailable, sessionUnavailable }
    private(set) var restorationNotice: RestorationNotice?
    var showsRestorationNotice = false
    private(set) var isRestoringLive = false
    private var pendingFixtureExit: (owner: AppShellModel, generation: UInt64, openDeveloperTools: Bool)?
    private var pendingScenario: (scenario: Scenario, owner: AppShellModel, generation: UInt64)?
    var scenarioTransitionFailed = false
    var fixtureCleanupFailed = false
    var hidesDeveloperStatus = false
    #endif

    init(
        environment: AppEnvironment,
        legacy: AppShellModel,
        router: AppRouter? = nil,
        liveLog: AppLog? = nil,
        fileManager: FileManager = .default
    ) {
        self.environment = environment
        self.legacy = legacy
        self.router = router ?? AppRouter()
        self.liveLog = liveLog
        self.fileManager = fileManager
        self.launchInterval = AppSignposts.beginLaunch()
        legacy.router = self.router
    }

    /// Launch restore for the runtime and its current group.
    func start() async {
        let generation = activationGeneration
        let group = legacy
        await group.launchRestore()
        guard generation == activationGeneration, legacy === group else { return }
        #if DEBUG
        reconcileRestorationSelection(for: group)
        #endif
        applyScenarioEntry()
        if let launchInterval {
            AppSignposts.endLaunch(launchInterval)
            self.launchInterval = nil
        }
        group.appLog.log(.info, .runtime, "app.launched")
    }

    /// Opens the surface a Debug scenario selects. Legacy surfaces still take
    /// their flag from the model until each feature owns its route; the entry
    /// mapping itself lives here so previews and the gallery get the same
    /// destination as a test launch.
    private func applyScenarioEntry() {
        switch environment.scenario.entry {
        case .settings:
            router.present(.settings)
        case .diagnostics:
            router.present(.diagnostics)
        case .sessionSwitcher:
            router.present(.sessionSwitcher)
        case .conversation, .invitation, .cloudSignIn, .serviceSelection:
            break
        }
    }

    /// Synchronous scene entry. The privacy shield and the rendering pause must be
/// applied before the system snapshots the app, so this performs the immediate
/// part and returns the ordered transition task. Background transitions also
/// flush the redacted log here instead of on a later turn.
    @discardableResult
    func scenePhaseDidChange(_ phase: AppScenePhase) -> Task<Void, Never> {
        if phase == .background {
            legacy.appLog.flush()
        }
        return legacy.scenePhaseDidChange(phase)
    }

    func handleScenePhase(_ phase: AppScenePhase) async {
        await scenePhaseDidChange(phase).value
    }

    func handleOpenURL(_ url: URL) async {
        await legacy.handleOpenURL(url)
    }

    /// One built group: the environment and the models it assembled.
    struct RuntimeGroup {
        let environment: AppEnvironment
        let model: AppShellModel
        let log: AppLog
    }

    /// Builds one runtime from launch arguments and the committed document.
    static func bootstrap(
        arguments: [String] = CommandLine.arguments,
        fileManager: FileManager = .default
    ) async -> AppRuntime? {
        #if DEBUG
        AppStorageLocations.cleanupStaleFixtureDirectories(fileManager: fileManager)
        #endif
        #if DEBUG
        let scenario = ScenarioCatalog.resolve(arguments: arguments)
        let isFixture = LaunchOptions(scenario: scenario, arguments: arguments).serviceMode == .fixtures
        if scenario.launch.bootstrapDelay > 0 {
            try? await Task.sleep(for: .seconds(scenario.launch.bootstrapDelay))
        }
        #else
        let scenario = Scenario.normal
        let isFixture = false
        #endif
        guard !Task.isCancelled else { return nil }
        let liveLog: AppLog? = isFixture ? nil : AppLog.live(appVersion: Self.appVersion)
        if let liveLog { AppLog.install(liveLog) }
        let group = await makeGroup(
            scenario: scenario,
            arguments: arguments,
            fileManager: fileManager
        )
        if let group {
            if Task.isCancelled {
                group.model.connectivity.stopMonitoring()
                group.model.service.stopWatch()
                #if DEBUG
                if group.environment.usesFixtures {
                    group.log.close()
                    try? AppStorageLocations.removeFixtureDataDirectory(group.environment.dataDirectory, fileManager: fileManager)
                }
                #endif
                return nil
            }
            AppLog.install(group.log)
            return AppRuntime(environment: group.environment, legacy: group.model, liveLog: liveLog, fileManager: fileManager)
        }
        // Failed fixture creation leaves the live runtime and its data untouched.
        return nil
    }

    /// Replaces the current group with one built for `scenario`. Debug only:
    /// Release has no scenario surface, so the group never changes at runtime.
    #if DEBUG
    /// A failed read does not prove the remembered selection disappeared.
    /// Keep it until a successful retry can establish what is available.
    func reconcileRestorationSelection(for group: AppShellModel) {
        guard legacy === group, let selection = pendingRestorationSelection,
              group.hostList.loadState == .loaded else { return }
        guard let hostId = selection.hostId else {
            pendingRestorationSelection = nil
            return
        }
        if !group.hostList.hosts.contains(where: { $0.hostId == hostId }) {
            restorationNotice = .hostUnavailable
        } else if let sessionId = selection.sessionId {
            guard group.sessionList.loadState == .loaded, group.sessionList.hostId == hostId else { return }
            if !group.sessionList.visibleSessions.contains(where: { $0.sessionId == sessionId }) {
                restorationNotice = .sessionUnavailable
            }
        }
        pendingRestorationSelection = nil
        showsRestorationNotice = restorationNotice != nil
    }

    @discardableResult
    func apply(_ scenario: Scenario, for owner: AppShellModel? = nil, generation: UInt64? = nil) async -> Bool {
        guard (owner == nil || legacy === owner),
              (generation == nil || legacy.activationGeneration == generation),
              !isTransitioning else { return false }
        if router.showsDeveloperTools {
            isTransitioning = true
            pendingScenario = (scenario, legacy, legacy.activationGeneration)
            router.showsDeveloperTools = false
            return true
        }
        isTransitioning = true
        defer { isTransitioning = false }
        guard let group = await Self.makeGroup(
            scenario: scenario,
            arguments: [],
            fileManager: fileManager
        ) else { return false }
        if !environment.usesFixtures {
            pendingRestorationSelection = nil
            restorationNotice = nil
            showsRestorationNotice = false
            savedLiveGroup = RuntimeGroup(environment: environment, model: legacy, log: legacy.appLog)
        }
        await suspendCurrentGroup()
        AppLog.install(group.log)
        environment = group.environment
        legacy = group.model
        legacy.router = router
        router.showsDeveloperTools = false
        router.dismiss()
        activationGeneration &+= 1
        applyScenarioEntry()
        return true
    }

    func completePendingScenario() async {
        guard let pending = pendingScenario else { return }
        pendingScenario = nil
        isTransitioning = false
        if !(await apply(pending.scenario, for: pending.owner, generation: pending.generation)) {
            scenarioTransitionFailed = true
        }
    }

    func exitFixture(
        for owner: AppShellModel? = nil,
        generation: UInt64? = nil,
        openDeveloperTools: Bool = false
    ) async {
        guard (owner == nil || legacy === owner),
              (generation == nil || legacy.activationGeneration == generation),
              environment.usesFixtures, !isTransitioning else { return }
        if router.bootstrapToolsPresented {
            router.dismiss()
        } else if router.showsDeveloperTools || router.presented != nil {
            pendingFixtureExit = (legacy, legacy.activationGeneration, openDeveloperTools)
            isTransitioning = true
            if router.showsDeveloperTools {
                router.showsDeveloperTools = false
            } else {
                router.dismiss()
            }
            return
        }
        isTransitioning = true
        isRestoringLive = true
        defer {
            isRestoringLive = false
            isTransitioning = false
        }
        let group: RuntimeGroup
        if let savedLiveGroup {
            group = savedLiveGroup
            pendingRestorationSelection = (
                hostId: group.model.conversation?.hostId ?? group.model.preferences.value.lastHostId,
                sessionId: group.model.conversation?.sessionId ?? group.model.preferences.value.lastSessionId
            )
        } else {
            let restoredLog = liveLog ?? AppLog.live(appVersion: Self.appVersion)
            guard let restored = await Self.makeGroup(
                scenario: .normal, arguments: [], fileManager: fileManager, liveLog: restoredLog
            ) else { return }
            liveLog = restoredLog
            group = restored
        }
        await suspendCurrentGroup()
        AppLog.install(group.log)
        environment = group.environment
        legacy = group.model
        legacy.router = router
        let wasRevoked = legacy.isRevoked
        let prefersInvitation = legacy.prefersInvitationAfterDeviceReset
        let pendingInvitation = legacy.pendingInvitationLink
        let outgoingStore = legacy.outgoingStore
        legacy.replaceRuntime(
            service: legacy.service,
            preferences: legacy.preferences,
            dataDirectory: legacy.dataDirectory,
            instance: legacy.activeInstance
        )
        legacy.isRevoked = wasRevoked
        legacy.prefersInvitationAfterDeviceReset = prefersInvitation
        legacy.pendingInvitationLink = pendingInvitation
        legacy.outgoingStore = outgoingStore
        router.dismiss()
        router.showsDeveloperTools = openDeveloperTools
        savedLiveGroup = nil
        activationGeneration &+= 1
    }

    func completePendingFixtureExit() async {
        guard let pending = pendingFixtureExit else { return }
        pendingFixtureExit = nil
        isTransitioning = false
        await exitFixture(for: pending.owner, generation: pending.generation, openDeveloperTools: pending.openDeveloperTools)
    }
    #endif

    @discardableResult
    func performServiceAction(
        for owner: AppShellModel,
        generation: UInt64,
        _ action: () async -> AppErrorCode?
    ) async -> AppErrorCode? {
        guard legacy === owner, owner.activationGeneration == generation,
              !environment.usesFixtures, !isTransitioning else { return .conflict }
        isTransitioning = true
        defer { isTransitioning = false }
        return await action()
    }

    @discardableResult
    func retryConfiguration(for owner: AppShellModel, generation: UInt64) async -> Bool {
        guard legacy === owner, owner.activationGeneration == generation,
              !environment.usesFixtures, legacy.configuration == nil, !isTransitioning else { return false }
        isTransitioning = true
        defer { isTransitioning = false }
        guard let group = await Self.makeGroup(
            scenario: .normal, arguments: [], fileManager: fileManager, liveLog: liveLog
        ), group.environment.configuration != nil else { return false }
        await suspendCurrentGroup()
        AppLog.install(group.log)
        environment = group.environment
        legacy = group.model
        legacy.router = router
        router.dismiss()
        activationGeneration &+= 1
        return true
    }

    private func suspendCurrentGroup() async {
        let group = legacy
        #if DEBUG
        let fixtureDirectory = environment.usesFixtures ? environment.dataDirectory : nil
        #endif
        group.activationGeneration &+= 1
        group.connectivity.stopMonitoring()
        if let cloud = group.cloudSignIn {
            switch cloud.phase {
            case .starting, .authorizing, .completing:
                await cloud.cancelSignIn()
            case .signedOut, .restoring, .signedIn:
                break
            }
        }
        let conversation = group.conversation
        await conversation?.suspendForBackground()
        group.service.stopWatch()
        conversation?.close()
        await conversation?.closeDraftFlushTask?.value
        group.conversation = nil
        group.didBootstrap = false
        group.isBootstrapping = false
        group.isLaunched = false
        #if DEBUG
        if let fixtureDirectory {
            group.appLog.close()
            if fileManager.fileExists(atPath: fixtureDirectory.path) {
                do {
                    try AppStorageLocations.removeFixtureDataDirectory(fixtureDirectory, fileManager: fileManager)
                } catch {
                    fixtureCleanupFailed = true
                }
            }
        }
        #endif
    }

    /// Builds the environment and the model group for one scenario.
    static func makeGroup(
        scenario: Scenario,
        arguments: [String],
        fileManager: FileManager,
        liveLog: AppLog? = nil
    ) async -> RuntimeGroup? {
        #if DEBUG
        let options = LaunchOptions(scenario: scenario, arguments: arguments)
        #else
        let options = LaunchOptions()
        #endif

        let dataDirectory: URL
        #if DEBUG
        if options.serviceMode == .fixtures {
            guard !scenario.launch.fixtureStorageUnavailable else { return nil }
            guard let fixtureDirectory = try? AppStorageLocations.makeFixtureDataDirectory(fileManager: fileManager) else {
                return nil
            }
            dataDirectory = fixtureDirectory
        } else {
            dataDirectory = (try? AppStorageLocations.prepareDataDirectory(fileManager: fileManager))
                ?? AppStorageLocations.applicationSupportDirectory(fileManager: fileManager)
        }
        #else
        dataDirectory = (try? AppStorageLocations.prepareDataDirectory(fileManager: fileManager))
            ?? AppStorageLocations.applicationSupportDirectory(fileManager: fileManager)
        #endif

        let draftStore: any DraftStore
        if let fileStore = try? FileDraftStore(dataDirectory: dataDirectory, fileManager: fileManager) {
            draftStore = fileStore
        } else {
            draftStore = InMemoryDraftStore()
        }

        let configuration: AppConfigurationStore?
        switch options.serviceMode {
        case .fixtures:
            #if DEBUG
            if scenario.launch.configurationUnavailable {
                configuration = nil
            } else {
                configuration = AppComposition.makeFixtureConfigurationStore(
                    dataDirectory: dataDirectory,
                    activeInstance: options.fixtureInstance
                )
            }
            #else
            configuration = nil
            #endif
        case .live:
            configuration = try? AppComposition.makeConfigurationStore(
                dataDirectory: dataDirectory
            )
        case .unavailable:
            configuration = nil
        }

        let activeInstance = configuration?.activeInstance
        let preferences = Self.instancePreferences(
            dataDirectory: dataDirectory,
            instanceId: activeInstance?.id ?? "unavailable",
            fallback: activeInstance?.id ?? "unavailable"
        )

        // Live groups share a process logger. Each fixture group owns an
        // isolated store and bridge, including its export staging directory.
        let appLog: AppLog
        #if DEBUG
        if options.serviceMode == .fixtures {
            appLog = AppLog(
                store: AppLogStore(
                    directory: dataDirectory.appendingPathComponent("logs", isDirectory: true),
                    fileManager: fileManager,
                    exportDirectory: dataDirectory.appendingPathComponent("log-export", isDirectory: true)
                ),
                appVersion: Self.appVersion
            )
        } else {
            appLog = liveLog ?? AppLog.shared
        }
        #else
        appLog = liveLog ?? AppLog.shared
        #endif
        let diagnosticBridge = CoreDiagnosticBridge(log: appLog)

        if options.serviceMode == .fixtures,
           options.seedPairedFixture || options.keychainLocked {
            preferences.update {
                $0.paired = true
                if $0.lastHostId == nil {
                    $0.lastHostId = LaunchOptions.fixtureInvitationHostId
                }
                if $0.lastSessionId == nil {
                    $0.lastSessionId = "s-001"
                }
            }
        }

        let environment = AppEnvironment(
            appVersion: Self.appVersion,
            dataDirectory: dataDirectory,
            scenario: scenario,
            clock: SystemClock(),
            uuid: { UUID() },
            configuration: configuration,
            activeInstance: activeInstance,
            usesFixtures: options.serviceMode == .fixtures,
            serviceFactory: { instance in
                try await Self.makeService(
                    for: instance,
                    options: options,
                    draftStore: draftStore,
                    initiallyPaired: false,
                    diagnosticSink: diagnosticBridge
                )
            },
            preferencesFactory: { instanceId, fallback in
                Self.instancePreferences(
                    dataDirectory: dataDirectory,
                    instanceId: instanceId,
                    fallback: fallback
                )
            }
        )

        let service: any SessionService
        if options.serviceMode == .fixtures, options.keychainLocked {
            // A locked Keychain keeps the pairing but cannot open the service;
            // the screen offers an explicit retry instead of a dead end.
            service = UnavailableSessionService(
                code: .keychainUnavailable,
                instanceId: activeInstance?.id ?? "fixtures"
            )
        } else if let activeInstance {
            service = (try? await Self.makeService(
                for: activeInstance,
                options: options,
                draftStore: draftStore,
                initiallyPaired: preferences.value.paired,
                recoverableFallback: true,
                diagnosticSink: diagnosticBridge
            )) ?? UnavailableSessionService()
        } else if options.serviceMode == .unavailable || (options.serviceMode == .live && configuration == nil) {
            service = UnavailableSessionService(
                code: .configuration,
                instanceId: "unavailable"
            )
        } else {
            service = UnavailableSessionService()
        }

        let legacy = AppShellModel(
            service: service,
            preferences: preferences,
            dataDirectory: activeInstance?.dataDirectory ?? dataDirectory,
            options: options,
            configuration: configuration,
            activeInstance: activeInstance,
            serviceFactory: { instance in
                try await environment.makeService(for: instance)
            },
            preferencesFactory: { instance in
                environment.makePreferences(instanceId: instance.id, fallback: instance.id)
            },
            appLog: appLog
        )

        return RuntimeGroup(environment: environment, model: legacy, log: appLog)
    }

    /// One service for one instance: fixtures for deterministic launches, or
    /// the live Core-backed service with a recoverable wrapper when opening
    /// fails transiently.
    private static func makeService(
        for instance: AppInstance,
        options: LaunchOptions,
        draftStore: any DraftStore,
        initiallyPaired: Bool,
        recoverableFallback: Bool = false,
        diagnosticSink: (any CoreDiagnosticSink)? = nil
    ) async throws -> any SessionService {
        switch options.serviceMode {
        case .fixtures:
            #if DEBUG
            return AppComposition.makeFixtureService(
                for: instance,
                options: options,
                draftStore: draftStore,
                initiallyPaired: initiallyPaired
            )
            #else
            throw SessionServiceError(.unsupportedCapability)
            #endif
        case .live, .unavailable:
            if options.keychainLocked {
                return AppComposition.makeRecoverableLiveService(
                    for: instance,
                    options: options,
                    appVersion: Self.appVersion,
                    diagnosticSink: diagnosticSink
                )
            }
            do {
                return try await AppComposition.makeLiveService(
                    for: instance,
                    options: options,
                    appVersion: Self.appVersion,
                    diagnosticSink: diagnosticSink
                )
            } catch {
                guard recoverableFallback else { throw error }
                // A transient Core/Keychain failure stays recoverable and
                // retries only on an explicit action or foreground return.
                return AppComposition.makeRecoverableLiveService(
                    for: instance,
                    options: options,
                    appVersion: Self.appVersion,
                    diagnosticSink: diagnosticSink
                )
            }
        }
    }

    private static func instancePreferences(
        dataDirectory: URL,
        instanceId: String,
        fallback: String
    ) -> PreferencesStore {
        let id = instanceId.isEmpty ? fallback : instanceId
        let directory = AppStorageLocations.instanceDirectory(
            in: dataDirectory,
            instanceId: id
        )
        try? FileManager.default.createDirectory(
            at: directory,
            withIntermediateDirectories: true
        )
        #if os(iOS)
        try? FileManager.default.setAttributes(
            [.protectionKey: FileProtectionType.complete],
            ofItemAtPath: directory.path
        )
        #endif
        return PreferencesStore(directory: directory)
    }

    static var appVersion: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "0.1.0"
    }
}
