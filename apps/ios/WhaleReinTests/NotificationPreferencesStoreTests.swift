// Device-local notification preferences: defaults, persistence and suite
// isolation.

import Foundation
import XCTest
@testable import WhaleRein

@MainActor
final class NotificationPreferencesStoreTests: XCTestCase {
    private var suiteName: String!

    override func setUp() {
        super.setUp()
        suiteName = "whalerein.tests.preferences.\(UUID().uuidString)"
        UserDefaults(suiteName: suiteName)?.removePersistentDomain(forName: suiteName)
    }

    override func tearDown() {
        UserDefaults(suiteName: suiteName)?.removePersistentDomain(forName: suiteName)
        suiteName = nil
        super.tearDown()
    }

    private func defaults() throws -> UserDefaults {
        try XCTUnwrap(UserDefaults(suiteName: suiteName))
    }

    func testDefaultsAreAllEnabledExceptPrivacyAndAuthorization() throws {
        let store = NotificationPreferencesStore(defaults: try defaults())
        XCTAssertTrue(store.alertsEnabled)
        XCTAssertTrue(store.approvalsEnabled)
        XCTAssertTrue(store.completionEnabled)
        XCTAssertTrue(store.liveActivitiesEnabled)
        XCTAssertFalse(store.hidesTitleOnLockScreen)
        XCTAssertFalse(store.hasRequestedAuthorization)
    }

    func testWritesPersistAcrossInstances() throws {
        let suite = try defaults()
        let first = NotificationPreferencesStore(defaults: suite)
        first.alertsEnabled = false
        first.approvalsEnabled = false
        first.completionEnabled = false
        first.liveActivitiesEnabled = false
        first.hidesTitleOnLockScreen = true
        first.hasRequestedAuthorization = true

        let second = NotificationPreferencesStore(defaults: suite)
        XCTAssertFalse(second.alertsEnabled)
        XCTAssertFalse(second.approvalsEnabled)
        XCTAssertFalse(second.completionEnabled)
        XCTAssertFalse(second.liveActivitiesEnabled)
        XCTAssertTrue(second.hidesTitleOnLockScreen)
        XCTAssertTrue(second.hasRequestedAuthorization)
    }

    func testKeysUseTheNamespacedPrefix() throws {
        let store = NotificationPreferencesStore(defaults: try defaults())
        store.alertsEnabled = false
        XCTAssertTrue(NotificationPreferencesStore.Key.alertsEnabled.hasPrefix("whalerein.notifications."))
        XCTAssertEqual(
            try defaults().object(forKey: NotificationPreferencesStore.Key.alertsEnabled) as? Bool,
            false
        )
    }

    func testSuitesAreIsolated() throws {
        let otherName = "whalerein.tests.preferences.other.\(UUID().uuidString)"
        defer { UserDefaults(suiteName: otherName)?.removePersistentDomain(forName: otherName) }

        let first = NotificationPreferencesStore(defaults: try defaults())
        let second = NotificationPreferencesStore(
            defaults: try XCTUnwrap(UserDefaults(suiteName: otherName))
        )
        first.alertsEnabled = false
        XCTAssertTrue(second.alertsEnabled)
    }

    func testAppGroupDefaultsFallsBackWithoutFailure() throws {
        let defaults = NotificationPreferencesStore.appGroupDefaults(
            appGroupIdentifier: "group.whalerein.tests.\(UUID().uuidString)"
        )
        let store = NotificationPreferencesStore(defaults: defaults)
        XCTAssertTrue(store.alertsEnabled)
    }
}
