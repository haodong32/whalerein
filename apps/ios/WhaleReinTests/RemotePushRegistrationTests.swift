// Remote APNs registration mappings and Live Activity push-token forwarding.
//
// The device token is a bearer secret: these tests pin the lowercase hex wire
// encoding, the channel → APNs environment rule and the redacted log prefix,
// and prove the coordinator forwards activity tokens to the unbind/bind seam.

import Foundation
import XCTest
import WhaleReinMobile
@testable import WhaleRein

final class BuildInfoAPNsEnvironmentTests: XCTestCase {
    func testChannelSelectsTheAPNsEnvironment() {
        for (channel, expected) in [
            ("dev", "sandbox"),
            ("preview", "production"),
            ("prod", "production"),
            // Missing/unknown channels fail closed to the prod channel.
            ("", "production"),
            ("nonsense", "production"),
        ] {
            let info = BuildInfo.make(
                infoDictionary: [BuildInfo.Keys.channel: channel],
                devToolsEnabled: channel != "prod"
            )
            XCTAssertEqual(info.apnsEnvironment, expected, "channel \(channel)")
        }
    }
}

@MainActor
final class RemotePushRegistrationTests: XCTestCase {
    private var suiteName: String!
    private var preferences: NotificationPreferencesStore!

    override func setUp() {
        (preferences, _, suiteName) = NotificationTestSupport.makePreferences()
    }

    override func tearDown() {
        UserDefaults(suiteName: suiteName)?.removePersistentDomain(forName: suiteName)
        preferences = nil
        suiteName = nil
    }

    func testDeviceTokenEncodesAsLowercaseHex() {
        let data = Data([0x00, 0xab, 0xff, 0x10])
        XCTAssertEqual(RemotePushRegistration.tokenHex(data), "00abff10")
        XCTAssertEqual(RemotePushRegistration.tokenHex(Data()), "")
    }

    func testLogPrefixIsTruncatedAndNeverTheWholeToken() {
        let token = "0123456789abcdef"
        let prefix = RemotePushRegistration.tokenPrefix(token)
        XCTAssertEqual(prefix, "01234567")
        XCTAssertLessThan(prefix.count, token.count)
    }

    func testEnvironmentComesFromTheChannelNeverFromDebug() {
        XCTAssertEqual(RemotePushRegistration.environment(for: .dev), .sandbox)
        XCTAssertEqual(RemotePushRegistration.environment(for: .preview), .production)
        XCTAssertEqual(RemotePushRegistration.environment(for: .prod), .production)
    }

    func testPreferencesMirrorTheDeviceStore() {
        preferences.alertsEnabled = true
        preferences.approvalsEnabled = false
        preferences.completionEnabled = true
        preferences.liveActivitiesEnabled = false
        let mapped = RemotePushRegistration.preferences(preferences)
        XCTAssertTrue(mapped.alertsEnabled)
        XCTAssertFalse(mapped.approvalsEnabled)
        XCTAssertTrue(mapped.completionEnabled)
        XCTAssertFalse(mapped.liveActivitiesEnabled)
    }

    func testRegistrationActionCarriesTheWireContract() {
        let mapped = RemotePushRegistration.action(
            deviceTokenHex: "0011aabb",
            pushToStartTokenHex: "ccddeeff",
            channel: .dev,
            bundleIdentifier: "com.whalerein.ios",
            preferences: PushPreferences(
                alertsEnabled: true,
                approvalsEnabled: false,
                completionEnabled: true,
                liveActivitiesEnabled: false
            )
        )
        guard case let .setPushRegistration(
            platform,
            bundleId,
            environment,
            deviceToken,
            pushToStartToken,
            actionPreferences
        ) = mapped else {
            return XCTFail("unexpected action \(mapped)")
        }
        XCTAssertEqual(platform, .ios)
        XCTAssertEqual(bundleId, "com.whalerein.ios")
        XCTAssertEqual(environment, .sandbox)
        XCTAssertEqual(deviceToken, "0011aabb")
        XCTAssertEqual(pushToStartToken, "ccddeeff")
        XCTAssertTrue(actionPreferences.alertsEnabled)
        XCTAssertFalse(actionPreferences.approvalsEnabled)
        XCTAssertTrue(actionPreferences.completionEnabled)
        XCTAssertFalse(actionPreferences.liveActivitiesEnabled)
    }

    func testLiveActivityActionBindsAndUnbinds() {
        let bound = RemotePushRegistration.liveActivityAction(
            hostId: "host-1",
            sessionId: "session-1",
            routeKey: String(repeating: "a", count: 32),
            activityTokenHex: "0011aabb",
            startedAtUnixMs: 42
        )
        guard case let .setLiveActivityRegistration(session, routeKey, activityToken, startedAt) = bound
        else {
            return XCTFail("unexpected action \(bound)")
        }
        XCTAssertEqual(session.hostId, "host-1")
        XCTAssertEqual(session.sessionId, "session-1")
        XCTAssertEqual(routeKey, String(repeating: "a", count: 32))
        XCTAssertEqual(activityToken, "0011aabb")
        XCTAssertEqual(startedAt, 42)

        let unbound = RemotePushRegistration.liveActivityAction(
            hostId: "host-1",
            sessionId: "session-1",
            routeKey: String(repeating: "a", count: 32),
            activityTokenHex: nil,
            startedAtUnixMs: 42
        )
        guard case let .setLiveActivityRegistration(_, _, token, _) = unbound else {
            return XCTFail("unexpected action \(unbound)")
        }
        XCTAssertNil(token)
    }
}

@MainActor
final class LiveActivityPushTokenForwardingTests: XCTestCase {
    private var directory: URL!
    private var provider: FakeLiveActivityProvider!
    private var preferences: NotificationPreferencesStore!
    private var metadataStore: NotificationMetadataStore!
    private var log: AppLog!
    private var suiteName: String!

    override func setUpWithError() throws {
        directory = try NotificationTestSupport.makeDirectory()
        (preferences, _, suiteName) = NotificationTestSupport.makePreferences()
        provider = FakeLiveActivityProvider()
        metadataStore = NotificationTestSupport.makeMetadataStore(in: directory)
        log = NotificationTestSupport.makeLog(in: directory)
    }

    override func tearDownWithError() throws {
        UserDefaults(suiteName: suiteName)?.removePersistentDomain(forName: suiteName)
        try? FileManager.default.removeItem(at: directory)
        directory = nil
        provider = nil
        preferences = nil
        metadataStore = nil
        log = nil
        suiteName = nil
    }

    private func makeCoordinator(
        forwarded: @escaping (LiveActivityPushToken) -> Void,
        pushToStart: @escaping (String) -> Void = { _ in }
    ) -> SessionLiveActivityCoordinator {
        SessionLiveActivityCoordinator(
            provider: provider,
            preferences: preferences,
            metadataStore: metadataStore,
            log: log,
            clock: { Date(timeIntervalSince1970: 1_700_000_000) },
            onPushToken: forwarded,
            onPushToStartToken: pushToStart
        )
    }

    func testActivityPushTokenIsForwardedWithItsIdentity() async {
        var forwarded: [LiveActivityPushToken] = []
        let coordinator = makeCoordinator(forwarded: { forwarded.append($0) })
        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .running),
            hidesTitleOnLockScreen: false
        )
        XCTAssertEqual(provider.pushTokenObservationIds, ["activity-1"])

        provider.emitPushToken(activityId: "activity-1", token: Data([0xab, 0xcd, 0x01]))
        await drainMainActor()

        XCTAssertEqual(forwarded.count, 1)
        XCTAssertEqual(forwarded.first?.routeKey, "0123456789abcdef0123456789abcdef")
        XCTAssertEqual(forwarded.first?.hostId, "host-1")
        XCTAssertEqual(forwarded.first?.sessionId, "session-1")
        XCTAssertEqual(forwarded.first?.tokenHex, "abcd01")
        XCTAssertEqual(forwarded.first?.startedAtUnixMs, 1_700_000_000_000)
    }

    func testEndingTheActivityForwardsAnUnbind() async {
        var forwarded: [LiveActivityPushToken] = []
        let coordinator = makeCoordinator(forwarded: { forwarded.append($0) })
        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .running),
            hidesTitleOnLockScreen: false
        )
        provider.emitPushToken(activityId: "activity-1", token: Data([0x01]))
        await drainMainActor()

        await coordinator.apply(projection: nil, hidesTitleOnLockScreen: false)
        await drainMainActor()

        XCTAssertEqual(forwarded.last?.tokenHex, "", "an ended activity unbinds the Cloud row")
        XCTAssertEqual(forwarded.last?.routeKey, "0123456789abcdef0123456789abcdef")
    }

    func testPushToStartTokenIsForwarded() async {
        var pushToStart: [String] = []
        let coordinator = makeCoordinator(forwarded: { _ in }, pushToStart: { pushToStart.append($0) })
        coordinator.startPushTokenObservation()
        XCTAssertEqual(provider.pushToStartObservationCount, 1)

        provider.emitPushToStartToken(Data([0xde, 0xad]))
        await drainMainActor()
        XCTAssertEqual(pushToStart, ["dead"])
    }

    private func drainMainActor() async {
        for _ in 0..<5 {
            await Task.yield()
        }
    }
}

@MainActor
final class NotificationRuntimeWiringTests: XCTestCase {
    private var directory: URL!
    private var center: SpyNotificationCenter!
    private var provider: FakeLiveActivityProvider!
    private var preferences: NotificationPreferencesStore!
    private var metadataStore: NotificationMetadataStore!
    private var suiteName: String!

    override func setUpWithError() throws {
        directory = try NotificationTestSupport.makeDirectory()
        (preferences, _, suiteName) = NotificationTestSupport.makePreferences()
        center = SpyNotificationCenter()
        provider = FakeLiveActivityProvider()
        metadataStore = NotificationTestSupport.makeMetadataStore(in: directory)
    }

    override func tearDownWithError() throws {
        UserDefaults(suiteName: suiteName)?.removePersistentDomain(forName: suiteName)
        try? FileManager.default.removeItem(at: directory)
        directory = nil
        center = nil
        provider = nil
        preferences = nil
        metadataStore = nil
        suiteName = nil
    }

    private func makeRuntime(
        usesFixtures: Bool = false,
        bridge: AppStateBridge? = nil
    ) throws -> AppRuntime {
        let config = try AppComposition.makeConfigurationStore(dataDirectory: directory)
        let activeBridge = try bridge ?? AppStateBridge.scenario("sessions.multi-workspace")
        let environment = AppEnvironment(
            appVersion: "0.1.0-test",
            dataDirectory: directory,
            scenario: .normal,
            clock: SystemClock(),
            uuid: UUID.init,
            configuration: config,
            activeInstance: config.activeInstance,
            usesFixtures: usesFixtures,
            bridgeFactory: { _ in try AppStateBridge.scenario("sessions.multi-workspace") },
            notificationCenter: center,
            liveActivityProvider: provider,
            notificationPreferences: preferences,
            notificationMetadataStore: metadataStore
        )
        return AppRuntime(environment: environment, bridge: activeBridge)
    }

    func testColdLaunchStartsPushToStartObservationAndWiresTokens() async throws {
        let runtime = try makeRuntime()
        XCTAssertEqual(provider.pushToStartObservationCount, 1)

        provider.emitPushToStartToken(Data([0xca, 0xfe]))
        await drainMainActor()
        XCTAssertEqual(runtime.remotePushToStartToken, "cafe")
    }

    func testInstallCallbacksRewiresOnInstructionSentAfterBridgeReplacement() throws {
        let runtime = try makeRuntime(usesFixtures: false)
        XCTAssertNotNil(runtime.bridge?.onInstructionSent)

        let replacement = try AppStateBridge.scenario("sessions.multi-workspace")
        XCTAssertNil(replacement.onInstructionSent)
        runtime.bridge = replacement
        runtime.installCallbacks()
        XCTAssertNotNil(replacement.onInstructionSent)
    }

    func testCleanupCancelsNotificationsTaskAndClearsPendingFlag() throws {
        let runtime = try makeRuntime()
        runtime.notificationsDidChange()
        XCTAssertNotNil(runtime.notificationsTask)
        XCTAssertTrue(runtime.notificationsPending)

        runtime.cleanupIdentityScopedNotifications()
        XCTAssertNil(runtime.notificationsTask)
        XCTAssertFalse(runtime.notificationsPending)
    }

    func testIdentityCleanupClearsRemoteDeliveredNotifications() async throws {
        let runtime = try makeRuntime()
        center.simulateRemoteDelivery(
            identifier: "remote-approval",
            userInfo: [
                NotificationRoute.routeKeyKey: "11111111111111111111111111111111",
                NotificationRoute.hostIdKey: "host-1",
                NotificationRoute.sessionIdKey: "session-1",
            ]
        )

        runtime.cleanupIdentityScopedNotifications()
        await drainMainActor()

        XCTAssertTrue(
            center.deliveredRequests.isEmpty,
            "sign-out/instance switch must clear remote-delivered notifications"
        )
    }

    func testDisablingAlertsClearsRemoteDeliveredNotifications() async throws {
        let runtime = try makeRuntime()
        center.simulateRemoteDelivery(
            identifier: "remote-approval",
            userInfo: [
                NotificationRoute.routeKeyKey: "11111111111111111111111111111111",
                NotificationRoute.hostIdKey: "host-1",
                NotificationRoute.sessionIdKey: "session-1",
            ]
        )

        preferences.alertsEnabled = false
        runtime.notificationPreferencesDidChange()
        await drainMainActor()

        XCTAssertTrue(
            center.deliveredRequests.isEmpty,
            "the master switch must clear the remote copies already in Notification Center"
        )
    }

    private static func routeKeyOnlyRemoteUserInfo(
        routeKey: String = "55555555555555555555555555555555"
    ) -> [AnyHashable: Any] {
        [
            WhalereinPushPayload.dictionaryKey: [
                "v": 1,
                "route_key": routeKey,
                "event_id": "fedcba9876543210fedcba9876543210",
                "phase": "awaiting_approval",
            ],
        ]
    }

    func testRouteKeyOnlyRemoteAlertPresentsForegroundBanner() throws {
        let runtime = try makeRuntime()
        let route = try XCTUnwrap(
            NotificationRoute(userInfo: Self.routeKeyOnlyRemoteUserInfo())
        )
        let routing = runtime.makeNotificationRouting()

        XCTAssertEqual(
            routing.shouldPresent(route),
            [.banner, .sound],
            "a valid remote alert without local metadata must still show a foreground banner"
        )
        runtime.notificationOpenRouteKey = route.routeKey
        XCTAssertEqual(
            routing.shouldPresent(route),
            [],
            "the session already on screen stays silent"
        )
        runtime.notificationOpenRouteKey = nil
        preferences.alertsEnabled = false
        XCTAssertEqual(routing.shouldPresent(route), [])
    }

    func testForegroundPresentationFailsClosedBeforeRoutingIsInstalled() throws {
        let route = try XCTUnwrap(
            NotificationRoute(userInfo: Self.routeKeyOnlyRemoteUserInfo())
        )
        XCTAssertEqual(
            AppDelegate.foregroundPresentation(routing: nil, route: route),
            [],
            "the launch window before runtime routing is installed must not show an unvetted banner"
        )
        let runtime = try makeRuntime()
        let routing = runtime.makeNotificationRouting()
        XCTAssertEqual(
            AppDelegate.foregroundPresentation(routing: routing, route: route),
            [.banner, .sound],
            "after install the runtime policy still presents valid remote alerts"
        )
    }

    func testRouteKeyOnlyNotificationTapFallsBackToSessionList() throws {
        let runtime = try makeRuntime()
        runtime.conversation = AppRuntime.ActiveConversation(
            hostId: "host-1",
            sessionId: "session-9",
            title: "Another session"
        )
        let route = try XCTUnwrap(
            NotificationRoute(userInfo: Self.routeKeyOnlyRemoteUserInfo())
        )
        let sequence = runtime.deepLinkSequence

        runtime.handleNotificationOpen(route)

        XCTAssertNil(
            runtime.conversation,
            "a route-less alert must fall back to the session list"
        )
        XCTAssertNil(runtime.pendingDeepLink)
        XCTAssertEqual(
            runtime.deepLinkSequence,
            sequence,
            "no foreign session deep link is dispatched"
        )
    }

    func testEnrichedApprovalTapOpensSessionAndQueuesApprovalFocus() async throws {
        let bridge = try AppStateBridge.scenario("activity.awaiting-approval")
        let runtime = try makeRuntime(bridge: bridge)
        let hostId = try XCTUnwrap(bridge.hosts.first?.hostId)
        let route = NotificationRoute(
            routeKey: String(repeating: "5", count: 32),
            hostId: hostId,
            sessionId: "session-activity",
            phase: SessionActivityPhaseValue.awaitingApproval.rawValue
        )

        runtime.handleNotificationOpen(route)

        XCTAssertEqual(runtime.conversation?.sessionId, "session-activity")
        XCTAssertEqual(bridge.pendingSessionFocus?.hostId, hostId)
        XCTAssertEqual(bridge.pendingSessionFocus?.sessionId, "session-activity")
        XCTAssertEqual(
            bridge.pendingSessionFocus?.target,
            .approval(nil),
            "an approval alert tap must queue the matching action sheet"
        )
    }

    func testNotificationSnapshotMirrorsSessionRowsIntoTheMetadataIndex() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let runtime = try makeRuntime(bridge: bridge)
        let hostId = try XCTUnwrap(bridge.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        let row = try XCTUnwrap(
            bridge.sessionRows.first { !$0.routeKey.isEmpty && !$0.title.isEmpty }
        )

        runtime.notificationsDidChange()

        let mirrored = await waitUntil {
            (try? self.metadataStore.entry(forRouteKey: row.routeKey)?.title) == row.title
        }
        XCTAssertTrue(
            mirrored,
            "the NSE metadata index must learn every session row's title and routing identity"
        )
        let entry = try XCTUnwrap(try metadataStore.entry(forRouteKey: row.routeKey))
        XCTAssertEqual(entry.hostId, row.hostId)
        XCTAssertEqual(entry.sessionId, row.sessionId)
        XCTAssertEqual(entry.hostLabel, row.hostLabel)
        XCTAssertEqual(entry.workspaceLabel, row.workspaceName)
    }

    func testDisablingAlertsWhileLiveActivitiesEnabledKeepsRemoteRegistration() async throws {
        let runtime = try makeRuntime()
        let delegate = AppDelegate()
        runtime.installNotificationDelegate(delegate)
        preferences.alertsEnabled = true
        preferences.liveActivitiesEnabled = true
        center.status = .authorized
        runtime.handleRemoteDeviceToken("0011aabb")
        await drainMainActor()

        // Turning off alerts alone must not clear the registration when Live
        // Activities are still enabled.
        preferences.alertsEnabled = false
        runtime.notificationPreferencesDidChange()
        await drainMainActor()
        XCTAssertTrue(runtime.notificationsAuthorized)
        XCTAssertEqual(provider.endAllCalls.count, 0)

        // Turning off Live Activities as well disables them.
        preferences.liveActivitiesEnabled = false
        runtime.notificationPreferencesDidChange()
        await drainMainActor()
        XCTAssertEqual(provider.endAllCalls, [true])
    }

    func testSwitchInstanceRunsNotificationsDidFinishLaunchRestore() async throws {
        let runtime = try makeRuntime()
        center.status = .authorized
        XCTAssertFalse(runtime.notificationsAuthorized)

        let error = await runtime.switchInstance(id: "standalone")
        XCTAssertNil(error)
        XCTAssertTrue(runtime.notificationsAuthorized)
        XCTAssertEqual(provider.pushToStartObservationCount, 2)
    }

    private func drainMainActor() async {
        for _ in 0..<10 {
            await Task.yield()
        }
    }

    private func waitUntil(
        attempts: Int = 100,
        _ condition: @MainActor () -> Bool
    ) async -> Bool {
        for _ in 0..<attempts {
            if condition() { return true }
            await Task.yield()
            try? await Task.sleep(for: .milliseconds(10))
        }
        return condition()
    }
}
