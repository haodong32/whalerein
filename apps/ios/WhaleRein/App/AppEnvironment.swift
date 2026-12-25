// The single assembly point of the client.

import Foundation

protocol AppClock: Sendable {
    var now: Date { get }
    func sleep(for duration: Duration) async throws
}

struct SystemClock: AppClock {
    var now: Date { Date() }

    func sleep(for duration: Duration) async throws {
        try await Task.sleep(for: duration)
    }
}

@MainActor
struct AppEnvironment {
    let appVersion: String
    let dataDirectory: URL
    let scenario: Scenario
    let clock: any AppClock
    let uuid: @Sendable () -> UUID
    let configuration: AppConfigurationStore?
    let activeInstance: AppInstance?
    let usesFixtures: Bool
    /// OS background-execution adapter used by the scene lifecycle. Injected so
    /// tests can observe assertion begin/end/expiration deterministically.
    let backgroundExecution: any BackgroundExecutionProviding
    /// Native notification seam. Defaults to an inert adapter so existing test
    /// and preview assemblies never touch `UNUserNotificationCenter`.
    let notificationCenter: any NotificationCenterProviding
    /// Native Live Activity seam. Defaults to the unsupported stub.
    let liveActivityProvider: any LiveActivityProviding
    /// Device-local notification/Live-Activity preferences.
    let notificationPreferences: NotificationPreferencesStore
    /// Injected App Group metadata store (unit tests). Nil means the runtime
    /// resolves the channel's container for the active instance.
    let notificationMetadataStore: NotificationMetadataStore?
    /// Channel-specific App Group that holds the metadata index.
    let appGroupIdentifier: String

    private let bridgeFactory: @MainActor (AppInstance) async throws -> AppStateBridge

    init(
        appVersion: String,
        dataDirectory: URL,
        scenario: Scenario,
        clock: any AppClock,
        uuid: @escaping @Sendable () -> UUID,
        configuration: AppConfigurationStore?,
        activeInstance: AppInstance?,
        usesFixtures: Bool,
        bridgeFactory: @escaping @MainActor (AppInstance) async throws -> AppStateBridge,
        backgroundExecution: (any BackgroundExecutionProviding)? = nil,
        notificationCenter: (any NotificationCenterProviding)? = nil,
        liveActivityProvider: (any LiveActivityProviding)? = nil,
        notificationPreferences: NotificationPreferencesStore? = nil,
        notificationMetadataStore: NotificationMetadataStore? = nil,
        appGroupIdentifier: String = NotificationMetadataStore.appGroupIdentifier
    ) {
        self.appVersion = appVersion
        self.dataDirectory = dataDirectory
        self.scenario = scenario
        self.clock = clock
        self.uuid = uuid
        self.configuration = configuration
        self.activeInstance = activeInstance
        self.usesFixtures = usesFixtures
        self.bridgeFactory = bridgeFactory
        self.backgroundExecution = backgroundExecution ?? UIKitBackgroundExecutionProvider()
        self.notificationCenter = notificationCenter ?? InertNotificationCenter()
        self.liveActivityProvider = liveActivityProvider ?? UnsupportedLiveActivityProvider()
        self.notificationPreferences = notificationPreferences ?? NotificationPreferencesStore()
        self.notificationMetadataStore = notificationMetadataStore
        self.appGroupIdentifier = appGroupIdentifier
    }

    func makeBridge(for instance: AppInstance) async throws -> AppStateBridge {
        try await bridgeFactory(instance)
    }
}
