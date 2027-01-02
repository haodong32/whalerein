// Thin iOS runtime root. Owns the active AppStateBridge, per-instance
// configuration, scene lifecycle, and the small native sheet models.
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
    case failed(ErrorCode)
    case upgradeRequired(ErrorCode)
    case revoked
}

/// The single root surface selected for the current runtime state. Kept pure so
/// root routing (including locked-Keychain recovery) is testable without SwiftUI.
enum RootContent: Equatable, Sendable {
    case revoked
    case upgradeRequired
    case restoring
    case paired
    case cloudSignIn
    case keychainLocked
    case unavailable(BootstrapError)
    /// The unpaired Standalone root: the scan-first pairing container itself.
    case standalonePairing
}

/// One-shot notice that outlives the surface which produced it: a Host mutation
/// whose confirmed result arrived after its sheet was dismissed, or a pairing
/// link that was queued while another pairing step was in progress.
enum AppNotice: Equatable, Identifiable {
    case pairingLinkDiscarded
    case sessionCreated(hostId: String, sessionId: String, title: String?)

    var id: String {
        switch self {
        case .pairingLinkDiscarded:
            return "pairingLinkDiscarded"
        case let .sessionCreated(hostId, sessionId, _):
            return "sessionCreated:\(hostId)/\(sessionId)"
        }
    }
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
    /// Root-owned sheets and dialogs. Kept on the runtime so identity-loss
    /// transitions can dismiss presentation that belongs to the previous
    /// identity; see `RootPresentation`.
    let presentation = RootPresentation()
    let options: LaunchOptions
    var bridge: AppStateBridge?
    var activeInstance: AppInstance?
    var dataDirectory: URL
    var appLog: AppLog

    var diagnostics: DiagnosticsModel
    var settings: SettingsModel
    /// Settings self-hosted computer list/detail model for the active instance.
    var standaloneHosts: StandaloneHostsModel
    var cloudSignIn: CloudSignInModel?
    var accountSettings: AccountSettingsModel?

    // MARK: - Coordinator seams

    /// The runtime's orchestration is split into four cohesive stateless
    /// coordinators that take the runtime as an explicit dependency: cold
    /// launch, session/UI routing, identity/activation lifecycle, and OS
    /// scene/network lifecycle.
    @ObservationIgnored lazy var shellLaunch = ShellLaunchCoordinator(runtime: self)
    @ObservationIgnored lazy var sessionRouting = SessionRoutingCoordinator(runtime: self)
    @ObservationIgnored lazy var activation = ActivationCoordinator(runtime: self)
    @ObservationIgnored lazy var systemLifecycle = SystemLifecycleCoordinator(runtime: self)

    // MARK: - Notifications & Live Activities

    /// Notification / Live Activity settings page model.
    var notifications: NotificationSettingsModel
    /// Local notification delivery for Core's `SessionAlertEvent`s.
    var localNotifications: LocalNotificationCoordinator
    /// Single-session Live Activity focus.
    var liveActivity: SessionLiveActivityCoordinator
    @ObservationIgnored var notificationCenter: any NotificationCenterProviding
    @ObservationIgnored var liveActivityProvider: any LiveActivityProviding
    @ObservationIgnored var notificationPreferences: NotificationPreferencesStore
    @ObservationIgnored var notificationMetadataStore: NotificationMetadataStore
    @ObservationIgnored var notificationSettingsBridge: NotificationSettingsBridge
    @ObservationIgnored var notificationRouting: NotificationRouting
    /// Coalescing worker for projection-driven notification reconciliation.
    @ObservationIgnored var notificationsTask: Task<Void, Never>?
    @ObservationIgnored var notificationsPending = false
    /// Route key and session identity of the conversation the user is looking
    /// at, used to suppress the foreground banner for that same session even
    /// before its first activity projection or alert arrives.
    @ObservationIgnored var notificationOpenRouteKey: String?
    @ObservationIgnored var notificationOpenSession: (hostId: String, sessionId: String)?
    /// The app delegate that owns the system notification-center seam.
    @ObservationIgnored weak var notificationDelegate: AppDelegate?
    /// Latest APNs device token, lowercase hex. A bearer secret: it is forwarded
    /// to Core and never logged.
    @ObservationIgnored var remoteDeviceToken: String?
    /// Latest iOS 18 push-to-start token, lowercase hex.
    @ObservationIgnored var remotePushToStartToken: String?
    /// Latest system notification authorization decision. Drives remote
    /// registration and the reverse sync that clears a stale Cloud row.
    @ObservationIgnored var notificationsAuthorized = false
    /// True once the system-denial reverse sync cleared the registration.
    @ObservationIgnored var notificationDenialCleared = false
    /// Revision watermark for `(sessionList?.revision, shell?.revision)` so
    /// unchanged notification ticks skip redundant metadata batch passes.
    @ObservationIgnored var lastSyncedNotificationMetadataRevision: (UInt64?, UInt64?) = (nil, nil)

    /// Target for notification or URL deep-linking (APNs seam).
    enum SessionFocus: Equatable, Sendable {
        case approval(String? = nil)
        case question(String? = nil)
        case latest
    }

    enum DeepLinkTarget: Equatable, Sendable {
        case openSession(hostId: String, sessionId: String, focus: SessionFocus? = nil)
    }

    var pendingDeepLink: DeepLinkTarget?
    /// Monotonic count of deep links handed to the runtime. An in-flight
    /// bootstrap uses it to detect a link that arrived after its start snapshot.
    @ObservationIgnored var deepLinkSequence: UInt64 = 0
    /// Open Standalone pairing container (temporary bridge on Cloud, the active
    /// bridge on Standalone). Owned here so identity transitions can destroy it.
    var standaloneFlowSession: StandalonePairingFlowSession?
    /// Surfaced when the root pairing container cannot open (for example a
    /// materialize or bridge failure), so the root never shows an endless
    /// spinner. Retrying the root entry clears it.
    var standalonePairingRootError: BootstrapError?
    /// Surfaced when the activation switch after a completed pairing fails. The
    /// flow has already been dismissed at that point, so the root shows the one
    /// failure alert.
    var standaloneSwitchError: BootstrapError?
    var conversation: ActiveConversation?
    /// Shell-owned: a conversation whose watch a runtime replacement deferred
    /// while the scene was suspended. The fresh Core has no paused conversation,
    /// so the next foreground resume opens this one once.
    @ObservationIgnored var deferredForegroundOpen: ActiveConversation?
    var rootState: RootState = .restoring
    var selectedHostId: String?
    /// Shell-owned transient override for the paired root.
    ///
    /// Core's `ShellLandingState.paired` is the source of truth for the root
    /// business state. This override only covers the local transitions that
    /// intentionally outrun a stale shell projection: an identity exit that must
    /// leave the workbench immediately and a just-confirmed pairing. It is
    /// cleared as soon as Core's landing projection agrees.
    var pairedProjectionOverride: Bool?
    /// The paired root: Core's landing projection, or the transient override.
    var isPaired: Bool {
        get {
            guard !isRevoked else { return false }
            if let override = pairedProjectionOverride { return override }
            return bridge?.shell?.landing.isPairedLanding ?? false
        }
        set { pairedProjectionOverride = newValue }
    }
    /// Shell-owned transient override for the revoked root. Core's landing is the
    /// source of truth; a locally observed terminal transition sets it and the
    /// Standalone repair flow clears it while the repair pairing is in flight.
    var revokedOverride: Bool?
    /// Derived from Core's landing projection and the runtime's terminal
    /// repair/reset transitions.
    var isRevoked: Bool {
        if let override = revokedOverride { return override }
        if bridge?.shell?.landing.isRevokedLanding == true { return true }
        return rootState == .revoked
    }
    /// Protocol incompatibility is Core's landing decision, with the runtime's
    /// terminal transition as a shell-owned override.
    var isUpgradeRequired: Bool {
        if bridge?.shell?.landing.isUpgradeRequiredLanding == true { return true }
        if case .upgradeRequired = rootState { return true }
        return false
    }

    /// Single writer for the transient UI Host selection so the runtime and
    /// bridge agree, and the one adapter that forwards a user Host change to
    /// Core's `SetActiveHost`. Root routing reads Core's landing/active Host.
    func applySelectedHost(_ id: String?) {
        selectedHostId = id
        bridge?.selectedHostId = id
        guard let id, let bridge,
              bridge.shell?.hosts.contains(where: { $0.hostId == id }) == true,
              bridge.shell?.activeHost != id else { return }
        bridge.dispatchIgnoringFailure(.setActiveHost(hostId: id))
    }

    /// Reconcile the shell-owned paired override with Core's landing projection.
    ///
    /// `overriding` is only for local transitions: `true` right after a confirmed
    /// pairing, `false` when an identity exit must leave the workbench before the
    /// authoritative projection lands. Passing `nil` drops the override and lets
    /// Core's landing answer.
    func refreshPairedState(overriding: Bool? = nil) {
        // A revocation is terminal for the activation: a stale paired shell
        // projection that lands after `enterRevoked` must not resurrect it.
        guard !isRevoked else {
            pairedProjectionOverride = nil
            return
        }
        pairedProjectionOverride = overriding
    }
    var isAccessBlocked: Bool {
        isRevoked || isUpgradeRequired
    }
    var revocationForgetError: ErrorCode?
    /// A result the user still needs to see after the originating surface left.
    var notice: AppNotice?
    var isOfflineCached: Bool = false
    var prefersInvitationAfterDeviceReset: Bool = false
    var reasoningVisible: Bool = false
    var defaultRunningDelivery: AppDeliveryChoice = .queue

    var activationGeneration: UInt64 = 0
    var scene = AppSceneLifecycle()
    @ObservationIgnored var sceneTransitionTask: Task<Void, Never>?
    /// Independent grace window that keeps a short background trip connected.
    /// It owns the UIKit background assertion and never blocks the ordered
    /// scene transition task.
    @ObservationIgnored var backgroundDisconnectTask: Task<Void, Never>?
    var bootstrapError: BootstrapError?
    var isSwitchingInstance = false
    var launchInterval: OSSignpostIntervalState?
    let fileManager: FileManager
    var didBootstrap = false
    var bootstrappingGeneration: UInt64?
    var bootstrappingEpoch: UInt64?
    /// Invalidates an in-flight bootstrap across pairing/revocation/reset
    /// boundaries that do not replace the runtime.
    @ObservationIgnored var bootstrapEpoch: UInt64 = 0
    /// Invalidates pairing/lifecycle work across revocation, reset, sign-out
    /// and runtime replacement.
    @ObservationIgnored var lifecycleEpoch: UInt64 = 0
    var didFinishLaunchRestore = false
    var scenePhase: AppScenePhase = .active
    @ObservationIgnored var pathMonitor: NWPathMonitor?
    /// Last path signature reconciled with the live scene. Used as the baseline
    /// for deciding whether a newer path intent needs a reconnect.
    @ObservationIgnored var lastNetworkPathSignature: String?
    /// Newest path signature received from the monitor but not yet reconciled.
    /// Kept while the scene is inactive or a foreground resume is in flight.
    @ObservationIgnored var pendingNetworkPathSignature: String?
    /// Monotonic intent token; a reconnect that finishes after a newer callback
    /// must not commit its stale signature over the newer intent.
    @ObservationIgnored var networkPathIntentEpoch: UInt64 = 0
    /// Single MainActor drain for path reconciliation. One worker processes the
    /// newest pending intent; overlapping callbacks collapse into it.
    @ObservationIgnored var networkPathDrainTask: Task<Void, Never>?
    @ObservationIgnored var launchRestoreTask: Task<Void, Never>?
    @ObservationIgnored var launchRestoreGeneration: UInt64?
    /// Identity of the last pairing outcome the runtime already translated into
    /// an access transition. The projection keeps the terminal result until the
    /// next attempt, so this prevents one failure from re-entering (for example)
    /// the revoked state on every unrelated shell refresh.
    @ObservationIgnored var handledPairingOutcomeSignature: String?

    #if ENABLE_DEV_TOOLS
    /// App-level replacement hook used when a fixture session must return to
    /// the live instance. Injected by the app entry point.
    @ObservationIgnored var exitFixtureHandler: ((Bool) async -> Void)?
    var hidesDeveloperStatus = false
    #endif

    #if DEBUG
    var scenarioTransitionFailed = false
    /// Test seam for observing one launch-restore pass. Nil in normal use.
    @ObservationIgnored var launchRestoreProbe: ((UInt64) async -> Void)?
    /// Test seam for gating/reporting runtime-initiated session list loads.
    @ObservationIgnored var sessionLoadProbe: ((String) async -> Void)?
    /// Test seam for gating/observing the network-path reconnect worker before
    /// it dispatches `.reconnectConversation`.
    @ObservationIgnored var networkPathReconnectProbe: (() async -> Void)?
    /// Test seam for observing one foreground `.resume` dispatch.
    @ObservationIgnored var sceneResumeProbe: (() async -> Void)?
    #endif

    /// The six per-activation presentation models rebuilt whenever the runtime
    /// replaces its `AppStateBridge` (cold start, configuration retry, instance
    /// switch or fixture scenario). Constructing them in one place keeps the
    /// app-owned data directory, staging flag, CA presence and bridge ownership
    /// identical across every rebuild.
    struct ActivationModels {
        let diagnostics: DiagnosticsModel
        let settings: SettingsModel
        let standaloneHosts: StandaloneHostsModel
        let accountSettings: AccountSettingsModel?
    }

    /// Build the per-activation models for `bridge`.
    ///
    /// `environment.dataDirectory` is the app-owned root and is used for every
    /// displayed/staged path; Core's exclusive instance `data_dir` must never be
    /// passed here. `accountSettings` requires a bridge, so it stays nil when
    /// there is none.
    static func makeActivationModels(
        instance: AppInstance?,
        bridge: AppStateBridge?,
        environment: AppEnvironment,
        options: LaunchOptions,
        appLog: AppLog
    ) -> ActivationModels {
        ActivationModels(
            diagnostics: DiagnosticsModel(
                bridge: bridge,
                appVersion: environment.appVersion,
                stagingDirectory: AppStorageLocations.diagnosticsStagingDirectory(
                    in: environment.dataDirectory,
                    instanceId: instance?.id
                )
            ),
            settings: SettingsModel(
                bridge: bridge,
                appVersion: environment.appVersion,
                dataDirectory: environment.dataDirectory,
                isStaging: options.staging || instance?.environment == .staging,
                isFixtureBacked: environment.usesFixtures,
                onDeviceReset: {},
                appLog: appLog
            ),
            standaloneHosts: StandaloneHostsModel(
                bridge: bridge,
                hasCA: instance?.hasStandaloneCA ?? false
            ),
            accountSettings: bridge.map { AccountSettingsModel(bridge: $0) }
        )
    }

    init(
        environment: AppEnvironment,
        options: LaunchOptions = LaunchOptions(),
        bridge: AppStateBridge?,
        bootstrapError: BootstrapError? = nil,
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
        self.reasoningVisible = environment.configuration?.configuration.reasoningVisible ?? false
        self.defaultRunningDelivery = environment.configuration?.defaultRunningDelivery ?? .queue

        let notificationCenter = environment.notificationCenter
        let notificationPreferences = environment.notificationPreferences
        let liveActivityProvider = environment.liveActivityProvider
        let settingsBridge = NotificationSettingsBridge()
        let notificationComponents = Self.makeNotificationIdentityComponents(
            environment: environment,
            instanceId: environment.activeInstance?.id,
            center: notificationCenter,
            preferences: notificationPreferences,
            liveActivityProvider: liveActivityProvider,
            settingsBridge: settingsBridge,
            appLog: appLog
        )
        self.notificationCenter = notificationCenter
        self.notificationPreferences = notificationPreferences
        self.liveActivityProvider = liveActivityProvider
        self.notificationMetadataStore = notificationComponents.metadataStore
        self.localNotifications = notificationComponents.localNotifications
        self.liveActivity = notificationComponents.liveActivity
        self.notificationSettingsBridge = settingsBridge
        self.notifications = notificationComponents.notifications
        self.notificationRouting = .disabled

        // The shared builder is static because a designated initializer cannot
        // call the instance rebuild helper before every stored property exists;
        // the rebuild helper used by the runtime-replacement paths builds the
        // exact same set.
        let models = AppRuntime.makeActivationModels(
            instance: environment.activeInstance,
            bridge: bridge,
            environment: environment,
            options: options,
            appLog: appLog
        )
        self.diagnostics = models.diagnostics
        self.settings = models.settings
        self.standaloneHosts = models.standaloneHosts
        self.accountSettings = models.accountSettings
        self.cloudSignIn = nil
        self.launchInterval = AppSignposts.beginLaunch()
        self.cloudSignIn = makeCloudSignIn(bridge: bridge, instance: environment.activeInstance)
        refreshPairedState()
        applySelectedHost(
            bridge?.shell?.landing.pairedActiveHostId
                ?? bridge?.shell?.lastSession?.hostId
                ?? bridge?.shell?.defaultHost
        )
        // The bridge may arrive already constructed by the entry point; Core
        // still needs this instance's running-delivery preference.
        forwardDefaultRunningDelivery()
        installCallbacks()
        startNotificationIdentityObservation()
        self.notificationRouting = makeNotificationRouting()
        settingsBridge.onChange = { [weak self] in
            self?.notificationPreferencesDidChange()
        }
    }

    func installCallbacks() {
        let generation = activationGeneration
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
        bridge?.onAccessStateChanged = { [weak self] access in
            guard let self, self.activationGeneration == generation else { return }
            self.applyCoreAccess(access)
        }
        bridge?.onAuthStateChanged = { [weak self] auth in
            guard let self, self.activationGeneration == generation else { return }
            self.shellAuthDidChange(auth)
        }
        bridge?.onProjectionChanged = { [weak self] in
            guard let self, self.activationGeneration == generation else { return }
            self.projectionDidChange()
        }
        bridge?.onInstructionSent = { [weak self] in
            guard let self, self.activationGeneration == generation,
                  !self.environment.usesFixtures else { return }
            self.notifications.offerPermissionPromptIfNeeded()
        }
        if let access = bridge?.shell?.access {
            applyCoreAccess(access)
        }
        standaloneHosts.configure(
            importCA: { [weak self] pem in
                await self?.applySettingsCredentialChange(pem: pem) ?? .bridgeUnavailable(.unavailable)
            },
            removeCA: { [weak self] in
                await self?.applySettingsCredentialChange(pem: nil) ?? .bridgeUnavailable(.unavailable)
            }
        )
    }

    /// Settings CA management for the active Standalone instance. Core reads the
    /// trust root when the controller opens, so the activation is rebuilt after
    /// the instance config changes.
    private func applySettingsCredentialChange(pem: String?) async -> BootstrapError? {
        guard let config = environment.configuration,
              let instance = activeInstance,
              instance.isStandalone else { return .configuration }
        do {
            if let pem {
                _ = try config.importCA(instanceID: instance.id, pem: pem)
            } else {
                _ = try config.removeCA(instanceID: instance.id)
            }
        } catch let error as BootstrapError {
            return error
        } catch {
            return .configuration
        }
        return await switchInstance(id: instance.id)
    }

    /// Bootstrap owns the activation's first Host and session load. The paired
    /// workbench appears before bootstrap finishes because
    /// `didFinishLaunchRestore` is set first, so the list's automatic refresh
    /// must not start a competing session load (which would supersede
    /// bootstrap's token and let bootstrap observe an empty in-flight page).
    var isBootstrapInFlight: Bool {
        bootstrappingGeneration == activationGeneration
            && bootstrappingEpoch == bootstrapEpoch
    }

    /// Build the Cloud sign-in model for one activation. The fence captures the
    /// activation identity so a late callback from a replaced instance is
    /// ignored instead of acting on the new activation.
    func makeCloudSignIn(
        bridge: AppStateBridge?,
        instance: AppInstance?
    ) -> CloudSignInModel? {
        guard let bridge, let instance, instance.service == .cloud else {
            return nil
        }
        let instanceId = instance.id
        let generation = activationGeneration
        return CloudSignInModel(
            bridge: bridge,
            fence: CloudSignInFence(
                instanceId: instanceId,
                activationGeneration: generation
            ),
            fenceIsCurrent: { [weak self] in
                self?.activationGeneration == generation && self?.activeInstance?.id == instanceId
            }
        )
    }

    deinit {
        pathMonitor?.cancel()
        notificationsTask?.cancel()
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
        let appGroupIdentifier = Self.notificationAppGroupIdentifier
        let notificationDependencies = Self.makeNotificationDependencies(
            appGroupIdentifier: appGroupIdentifier
        )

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
            let env = AppEnvironment(
                appVersion: appVersion,
                dataDirectory: fixtureDir,
                scenario: scenario,
                clock: SystemClock(),
                uuid: { UUID() },
                configuration: config,
                activeInstance: active,
                usesFixtures: true,
                bridgeFactory: { _ in
                    guard let b = AppComposition.makeScenarioBridge(for: scenario) else {
                        throw BootstrapError.bridgeUnavailable(.unavailable)
                    }
                    return b
                },
                notificationCenter: notificationDependencies.center,
                liveActivityProvider: notificationDependencies.liveActivityProvider,
                notificationPreferences: notificationDependencies.preferences,
                appGroupIdentifier: appGroupIdentifier
            )
            guard let bridge = AppComposition.makeScenarioBridge(for: scenario) else {
                // A requested scenario Core cannot construct must fail loudly:
                // continuing with no bridge would hide the broken scenario id
                // behind an empty root. The scenario id is developer launch
                // input, never user content.
                log.log(
                    .error,
                    .runtime,
                    "app.scenario.failed",
                    fields: ["scenario": scenario.id]
                )
                return AppRuntime(
                    environment: env,
                    options: options,
                    bridge: nil,
                    bootstrapError: .configuration,
                    appLog: log,
                    fileManager: fileManager
                )
            }
            bridge.shellInstanceDirectory = active.shellDirectory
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
        var bootstrapError: BootstrapError?
        do {
            config = try AppComposition.makeConfigurationStore(dataDirectory: rootDir)
        } catch {
            let failure = (error as? BootstrapError) ?? .configuration
            bootstrapError = failure
            log.log(
                .error,
                .runtime,
                "app.configuration.failed",
                fields: ["stage": "bootstrap", "code": failure.logToken]
            )
            config = nil
        }
        let active = config?.activeInstance
        if let config {
            // Drop verified attachment caches of instances the authoritative
            // document no longer lists.
            AppStorageLocations.pruneAttachmentCacheDirectories(
                keeping: Set(config.instances.map(\.id)),
                fileManager: fileManager
            )
        }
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
                let failure = (error as? BootstrapError) ?? .bridgeUnavailable(.internal)
                bootstrapError = failure
                log.log(
                    .error,
                    .runtime,
                    "app.bridge.failed",
                    fields: ["stage": "bootstrap", "code": failure.logToken]
                )
            }
        }
        let env = AppEnvironment(
            appVersion: appVersion,
            dataDirectory: rootDir,
            scenario: scenario,
            clock: SystemClock(),
            uuid: { UUID() },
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
            notificationCenter: notificationDependencies.center,
            liveActivityProvider: notificationDependencies.liveActivityProvider,
            notificationPreferences: notificationDependencies.preferences,
            appGroupIdentifier: appGroupIdentifier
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
                    await self?.switchToService(option) ?? .bridgeUnavailable(.unavailable)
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

extension AppRuntime {
    /// Resolve the root surface from Core's landing projection plus the
    /// shell-owned overrides Core cannot observe.
    ///
    /// Precedence: revoked/upgrade (landing or a terminal local transition) →
    /// pre-bridge Keychain/config failure → the UI restore gate → signed-in /
    /// unpaired / paired → the Standalone pairing container.
    var rootContent: RootContent {
        Self.rootContent(
            landing: bridge?.shell?.landing,
            isRevoked: isRevoked,
            isUpgradeRequired: isUpgradeRequired,
            bootstrapError: bootstrapError,
            hasBridge: bridge != nil,
            keychainUnavailable: bridge == nil && bootstrapError == .keychainUnavailable,
            didFinishLaunchRestore: didFinishLaunchRestore,
            isPaired: isPaired,
            hasCloudSignIn: cloudSignIn != nil,
            prefersInvitationAfterDeviceReset: prefersInvitationAfterDeviceReset
        )
    }

    /// Pure root routing over Core's landing projection and the shell overrides.
    nonisolated static func rootContent(
        landing: ShellLandingState?,
        isRevoked: Bool,
        isUpgradeRequired: Bool,
        bootstrapError: BootstrapError?,
        hasBridge: Bool,
        keychainUnavailable: Bool,
        didFinishLaunchRestore: Bool,
        isPaired: Bool,
        hasCloudSignIn: Bool,
        prefersInvitationAfterDeviceReset: Bool
    ) -> RootContent {
        if isRevoked { return .revoked }
        if isUpgradeRequired { return .upgradeRequired }
        if landing?.isRevokedLanding == true { return .revoked }
        if landing?.isUpgradeRequiredLanding == true { return .upgradeRequired }
        if keychainUnavailable { return .keychainLocked }
        // The shell owns the spinner timing: Core's landing may already answer
        // while the launch restore is still settling the first projection.
        if hasBridge, !didFinishLaunchRestore { return .restoring }
        if isPaired { return .paired }
        if hasCloudSignIn, !prefersInvitationAfterDeviceReset { return .cloudSignIn }
        if !hasBridge, !prefersInvitationAfterDeviceReset {
            return .unavailable(bootstrapError ?? .configuration)
        }
        return .standalonePairing
    }

    /// Re-project the root placeholder once a Host switch has loaded the new
    /// Host's session list. The sidebar and the detail column must agree even
    /// when no conversation is open, so a stale `.empty(.noSessions)` cannot
    /// outlive the Host that produced it. Blocking or in-flight root states
    /// keep their own meaning.
    nonisolated static func rootStateAfterHostSwitch(
        current: RootState,
        conversationOpen: Bool,
        hostsEmpty: Bool,
        hostHasSessions: Bool,
        isSessionListLoading: Bool = false
    ) -> RootState {
        // An open conversation owns the detail column; its placeholder is not
        // what the user sees.
        guard !conversationOpen else { return current }
        switch current {
        case .revoked, .upgradeRequired, .restoring:
            return current
        case .ready, .empty, .failed:
            if hostsEmpty { return .empty(.noHosts) }
            if isSessionListLoading { return .ready }
            return hostHasSessions ? .ready : .empty(.noSessions)
        }
    }

    /// The conversation a cold launch opens directly (Policy A).
    ///
    /// Core's landing projects the session only while the retained last session
    /// belongs to the active Host, its row is present in that Host's session
    /// list and it is running or awaiting confirmation. The shell only resolves
    /// the display title; it never re-derives the policy from session rows.
    nonisolated static func landingConversation(
        landing: ShellLandingState?,
        hostId: String,
        lastSession: LastSessionRef?
    ) -> (sessionId: String, title: String)? {
        guard let session = landing?.pairedLandingSession,
              session.hostId == hostId else { return nil }
        let title = lastSession.flatMap { ref in
            ref.hostId == session.hostId && ref.sessionId == session.sessionId ? ref.title : nil
        } ?? ""
        return (session.sessionId, title)
    }
}

// MARK: - Core shell landing helpers

extension ShellLandingState {
    var isPairedLanding: Bool {
        if case .paired = self { return true }
        return false
    }

    var isRevokedLanding: Bool {
        if case .revoked = self { return true }
        return false
    }

    var isUpgradeRequiredLanding: Bool {
        if case .upgradeRequired(_) = self { return true }
        return false
    }

    /// Core's active Host for the paired landing.
    var pairedActiveHostId: String? {
        if case let .paired(activeHostId, _) = self { return activeHostId }
        return nil
    }

    /// Policy A: the session Core projects as the direct cold-launch target.
    var pairedLandingSession: SessionRef? {
        if case let .paired(_, landingSession) = self { return landingSession }
        return nil
    }
}
