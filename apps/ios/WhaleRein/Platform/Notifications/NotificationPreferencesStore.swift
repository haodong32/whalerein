// Device-local notification preferences.
//
// The store is the single writer for the notification/Live-Activity toggles.
// Values live in `UserDefaults` under a fixed `whalerein.notifications.` prefix
// so an App Group suite (shared with the Phase 2 extension) can reuse the same
// keys. The default is fully on: a device that upgrades into this feature keeps
// receiving local reminders until the user turns them off.

import Foundation
import Observation

@MainActor
@Observable
final class NotificationPreferencesStore {
    enum Key {
        static let prefix = "whalerein.notifications."
        static let alertsEnabled = prefix + "alertsEnabled"
        static let approvalsEnabled = prefix + "approvalsEnabled"
        static let completionEnabled = prefix + "completionEnabled"
        static let liveActivitiesEnabled = prefix + "liveActivitiesEnabled"
        static let hidesTitleOnLockScreen = prefix + "hidesTitleOnLockScreen"
        static let hasRequestedAuthorization = prefix + "hasRequestedAuthorization"
        static let permissionPromptDismissCount = prefix + "permissionPromptDismissCount"
        static let permissionPromptNextEligibleAt = prefix + "permissionPromptNextEligibleAt"
    }

    @ObservationIgnored private let defaults: UserDefaults

    var alertsEnabled: Bool {
        didSet { defaults.set(alertsEnabled, forKey: Key.alertsEnabled) }
    }

    /// Approvals and question batches share one switch.
    var approvalsEnabled: Bool {
        didSet { defaults.set(approvalsEnabled, forKey: Key.approvalsEnabled) }
    }

    /// Completed and failed turns share one switch.
    var completionEnabled: Bool {
        didSet { defaults.set(completionEnabled, forKey: Key.completionEnabled) }
    }

    var liveActivitiesEnabled: Bool {
        didSet { defaults.set(liveActivitiesEnabled, forKey: Key.liveActivitiesEnabled) }
    }

    /// When true the lock screen and notification title carry the generic
    /// product name instead of the session title.
    var hidesTitleOnLockScreen: Bool {
        didSet { defaults.set(hidesTitleOnLockScreen, forKey: Key.hidesTitleOnLockScreen) }
    }

    /// True once the app has asked the OS for notification permission, so the
    /// first-run prompt is never repeated on every launch.
    var hasRequestedAuthorization: Bool {
        didSet { defaults.set(hasRequestedAuthorization, forKey: Key.hasRequestedAuthorization) }
    }

    /// Number of times the user dismissed the automatic notification permission
    /// prompt ("Not Now" or swipe-down). Drives the progressive backoff cooldown.
    var permissionPromptDismissCount: Int {
        didSet { defaults.set(permissionPromptDismissCount, forKey: Key.permissionPromptDismissCount) }
    }

    /// Earliest Unix timestamp (seconds) when the automatic notification
    /// permission prompt may be shown again after a dismissal.
    var permissionPromptNextEligibleAt: TimeInterval {
        didSet { defaults.set(permissionPromptNextEligibleAt, forKey: Key.permissionPromptNextEligibleAt) }
    }

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        self.alertsEnabled = Self.bool(defaults, Key.alertsEnabled, fallback: true)
        self.approvalsEnabled = Self.bool(defaults, Key.approvalsEnabled, fallback: true)
        self.completionEnabled = Self.bool(defaults, Key.completionEnabled, fallback: true)
        self.liveActivitiesEnabled = Self.bool(defaults, Key.liveActivitiesEnabled, fallback: true)
        self.hidesTitleOnLockScreen = Self.bool(defaults, Key.hidesTitleOnLockScreen, fallback: false)
        self.hasRequestedAuthorization = Self.bool(
            defaults,
            Key.hasRequestedAuthorization,
            fallback: false
        )
        self.permissionPromptDismissCount = max(
            0,
            defaults.integer(forKey: Key.permissionPromptDismissCount)
        )
        self.permissionPromptNextEligibleAt = defaults.double(
            forKey: Key.permissionPromptNextEligibleAt
        )
    }

    /// The App Group suite when the bundle is entitled to it; the standard suite
    /// otherwise (Catalyst, unit tests).
    static func appGroupDefaults(appGroupIdentifier: String) -> UserDefaults {
        UserDefaults(suiteName: appGroupIdentifier) ?? .standard
    }

    private static func bool(
        _ defaults: UserDefaults,
        _ key: String,
        fallback: Bool
    ) -> Bool {
        defaults.object(forKey: key) as? Bool ?? fallback
    }
}
