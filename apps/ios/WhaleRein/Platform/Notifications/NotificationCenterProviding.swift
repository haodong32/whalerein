// Narrow seam over `UNUserNotificationCenter`.
//
// The app runtime and the local-notification coordinator depend on this
// protocol only, so unit tests never touch the real system center. The system
// adapter is a stateless forwarder; every call resolves
// `UNUserNotificationCenter.current()` lazily.

import Foundation
import UserNotifications

@MainActor
protocol NotificationCenterProviding: AnyObject {
    func authorizationStatus() async -> UNAuthorizationStatus
    func requestAuthorization(options: UNAuthorizationOptions) async throws -> Bool
    func add(_ request: UNNotificationRequest) async throws
    func removePending(identifiers: [String])
    func removeDelivered(identifiers: [String])
    func setBadge(_ count: Int) async
    func setDelegate(_ delegate: UNUserNotificationCenterDelegate?)
}

/// Production adapter. Holds no state so it can be constructed before the
/// runtime injects it into `AppDelegate`.
@MainActor
final class SystemNotificationCenter: NotificationCenterProviding {
    private var center: UNUserNotificationCenter { UNUserNotificationCenter.current() }

    func authorizationStatus() async -> UNAuthorizationStatus {
        await center.notificationSettings().authorizationStatus
    }

    func requestAuthorization(options: UNAuthorizationOptions) async throws -> Bool {
        try await center.requestAuthorization(options: options)
    }

    func add(_ request: UNNotificationRequest) async throws {
        try await center.add(request)
    }

    func removePending(identifiers: [String]) {
        center.removePendingNotificationRequests(withIdentifiers: identifiers)
    }

    func removeDelivered(identifiers: [String]) {
        center.removeDeliveredNotifications(withIdentifiers: identifiers)
    }

    func setBadge(_ count: Int) async {
        try? await center.setBadgeCount(count)
    }

    func setDelegate(_ delegate: UNUserNotificationCenterDelegate?) {
        center.delegate = delegate
    }
}

/// Inert adapter used by the defaulted `AppEnvironment` dependencies (tests,
/// previews and any assembly that does not inject the system seam explicitly).
/// It never resolves `UNUserNotificationCenter.current()`.
@MainActor
final class InertNotificationCenter: NotificationCenterProviding {
    func authorizationStatus() async -> UNAuthorizationStatus { .notDetermined }

    func requestAuthorization(options: UNAuthorizationOptions) async throws -> Bool {
        _ = options
        return false
    }

    func add(_ request: UNNotificationRequest) async throws {
        _ = request
    }

    func removePending(identifiers: [String]) {
        _ = identifiers
    }

    func removeDelivered(identifiers: [String]) {
        _ = identifiers
    }

    func setBadge(_ count: Int) async {
        _ = count
    }

    func setDelegate(_ delegate: UNUserNotificationCenterDelegate?) {
        _ = delegate
    }
}
