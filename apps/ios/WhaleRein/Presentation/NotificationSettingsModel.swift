// Notification and Live-Activity settings presentation.
//
// The model is value-first: it renders one `NotificationSettingsState` and
// exposes a `NotificationSettingsActions` value to the view, so the same view
// can be built from a fixture without a model. All policy stays in Core or in
// the platform coordinators; this model only writes the device preferences and
// mirrors the OS authorization state.
//
// iOS Settings stays the upstream authority for whether alerts may appear at
// all (banners, sounds, badges, Focus, previews). The in-app page never repeats
// those switches: it selects which events alert the user and surfaces the
// system decision so a switch never claims "on" while the system would drop the
// notification.

import Foundation
import Observation
import UserNotifications

/// OS notification authorization, projected so the page can explain the real
/// state instead of showing a preference that cannot take effect yet.
enum NotificationAuthorizationState: Equatable, Sendable {
    /// The OS has not been asked; alerts cannot arrive until the user enables
    /// them once.
    case notDetermined
    /// Alerts are allowed (including provisional/ephemeral authorization).
    case authorized
    /// The user disabled notifications in iOS Settings (the OS reports device
    /// policy or parental-control restrictions as denied too); only that page
    /// can change it.
    case denied
}

/// System Live-Activity capability for this device.
enum LiveActivitySystemState: Equatable, Sendable {
    case available
    /// The user turned Live Activities off in iOS Settings.
    case systemDisabled
    /// The platform cannot render Live Activities at all (for example Catalyst).
    case unsupported
}

struct NotificationSettingsState: Equatable, Sendable {
    var alertsEnabled: Bool
    var approvalsEnabled: Bool
    var completionEnabled: Bool
    var liveActivitiesEnabled: Bool
    var hidesTitleOnLockScreen: Bool
    var authorization: NotificationAuthorizationState
    var liveActivitySystem: LiveActivitySystemState

    /// Whether the lock-screen title privacy control can be changed. Extracted
    /// from the view so the predicate is testable. The flag also hides the Live
    /// Activity title, so either surface can justify changing it: alerts, or
    /// Live Activities that this platform can render (a preference kept on
    /// while iOS Settings disables them still becomes effective once re-enabled;
    /// an unsupported platform never renders one).
    var hidesTitleToggleEnabled: Bool {
        alertsEnabled
            || (liveActivitiesEnabled && liveActivitySystem != .unsupported)
    }

    /// Whether the alert preferences can take effect. A denied system
    /// permission silently drops every alert before delivery, so the page
    /// renders the stored preferences as off and locks their switches instead
    /// of claiming they are on; the preference survives, so re-enabling
    /// notifications in iOS Settings restores it. `.notDetermined` stays
    /// interactive because the page offers the one-time enable action.
    var notificationAlertsInEffect: Bool {
        authorization != .denied
    }

    /// The value the master alert switch renders: the stored preference while
    /// the OS delivers alerts, and off while the system gate would drop them.
    var alertsSwitchOn: Bool {
        alertsEnabled && notificationAlertsInEffect
    }

    /// The value the child alert switches render. Like the master switch, a
    /// denied system permission projects them as off without clearing the
    /// stored preference.
    var approvalsSwitchOn: Bool {
        approvalsEnabled && notificationAlertsInEffect
    }

    var completionSwitchOn: Bool {
        completionEnabled && notificationAlertsInEffect
    }

    /// Whether the child alert rows can be changed: the master switch gates
    /// them, and a denied system permission makes every alert preference
    /// ineffective.
    var childAlertSwitchesEnabled: Bool {
        alertsEnabled && notificationAlertsInEffect
    }

    /// Whether the Live Activity switch can change its preference. An
    /// unsupported platform and a system-disabled capability both render it
    /// disabled (the preference survives either way and takes effect again
    /// once iOS Settings allows Live Activities).
    var liveActivitySwitchEnabled: Bool {
        liveActivitySystem == .available
    }
}

struct NotificationSettingsActions {
    var setAlertsEnabled: (Bool) -> Void
    var setApprovalsEnabled: (Bool) -> Void
    var setCompletionEnabled: (Bool) -> Void
    var setLiveActivitiesEnabled: (Bool) -> Void
    var setHidesTitleOnLockScreen: (Bool) -> Void
    var requestAuthorization: () -> Void
    var openSystemSettings: () -> Void
}

@MainActor
@Observable
final class NotificationSettingsModel {
    struct Dependencies {
        var preferences: NotificationPreferencesStore
        var authorizationStatus: @MainActor () async -> UNAuthorizationStatus
        var requestAuthorization: @MainActor () async -> Bool
        var liveActivitiesSystemEnabled: @MainActor () async -> Bool
        /// Whether this platform can render Live Activities at all. Defaults to
        /// supported so previews and tests that only care about the alert
        /// switches do not need to answer it.
        var liveActivitiesSupported: @MainActor () async -> Bool = { true }
        var openSystemSettings: @MainActor () -> Void
        /// Runtime reaction to a preference write: re-apply the Live Activity
        /// and clear or cancel delivery for the new state.
        var onChange: @MainActor () -> Void
        var clock: @MainActor () -> Date = Date.init
    }

    /// Progressive backoff cooldown after each dismissal of the automatic
    /// notification permission prompt ("Not Now" or swipe-down):
    /// 24h -> 3 days -> 7 days -> 30 days.
    static let permissionPromptBackoffIntervals: [TimeInterval] = [
        24 * 3600,
        3 * 24 * 3600,
        7 * 24 * 3600,
        30 * 24 * 3600,
    ]

    static func permissionPromptBackoffInterval(forDismissCount count: Int) -> TimeInterval {
        guard !permissionPromptBackoffIntervals.isEmpty else { return 24 * 3600 }
        let index = min(max(count - 1, 0), permissionPromptBackoffIntervals.count - 1)
        return permissionPromptBackoffIntervals[index]
    }

    private(set) var state: NotificationSettingsState
    private(set) var actions: NotificationSettingsActions
    /// First-run permission prompt. Never true on cold launch: it is only raised
    /// when the user enables the master switch (or offers an instruction) while
    /// the OS has not been asked yet.
    private(set) var showsPermissionPrompt = false

    @ObservationIgnored private let dependencies: Dependencies

    init(dependencies: Dependencies) {
        self.dependencies = dependencies
        let preferences = dependencies.preferences
        self.state = NotificationSettingsState(
            alertsEnabled: preferences.alertsEnabled,
            approvalsEnabled: preferences.approvalsEnabled,
            completionEnabled: preferences.completionEnabled,
            liveActivitiesEnabled: preferences.liveActivitiesEnabled,
            hidesTitleOnLockScreen: preferences.hidesTitleOnLockScreen,
            authorization: .notDetermined,
            liveActivitySystem: .available
        )
        self.actions = NotificationSettingsActions(
            setAlertsEnabled: { _ in },
            setApprovalsEnabled: { _ in },
            setCompletionEnabled: { _ in },
            setLiveActivitiesEnabled: { _ in },
            setHidesTitleOnLockScreen: { _ in },
            requestAuthorization: {},
            openSystemSettings: {}
        )
        self.actions = makeActions()
    }

    /// Re-reads the preference and OS authorization state.
    ///
    /// Called whenever the page appears, the app returns to the foreground and
    /// the scene finishes a launch restore, so a change made in iOS Settings is
    /// reflected without the user guessing which switch is authoritative.
    func refresh() async {
        refreshPreferences()
        let authorization = await dependencies.authorizationStatus()
        let liveActivitiesEnabled = await dependencies.liveActivitiesSystemEnabled()
        let liveActivitiesSupported = await dependencies.liveActivitiesSupported()
        let mappedAuthorization = Self.authorizationState(from: authorization)
        state.authorization = mappedAuthorization
        if mappedAuthorization != .notDetermined {
            if !dependencies.preferences.hasRequestedAuthorization {
                dependencies.preferences.hasRequestedAuthorization = true
            }
            showsPermissionPrompt = false
        }
        state.liveActivitySystem = Self.liveActivitySystemState(
            supported: liveActivitiesSupported,
            enabled: liveActivitiesEnabled
        )
    }

    func dismissPermissionPrompt(recordBackoff: Bool = true) {
        let wasShowing = showsPermissionPrompt
        showsPermissionPrompt = false
        guard wasShowing,
              recordBackoff,
              !dependencies.preferences.hasRequestedAuthorization
        else { return }
        let nextCount = dependencies.preferences.permissionPromptDismissCount + 1
        dependencies.preferences.permissionPromptDismissCount = nextCount
        let cooldown = Self.permissionPromptBackoffInterval(forDismissCount: nextCount)
        dependencies.preferences.permissionPromptNextEligibleAt =
            dependencies.clock().timeIntervalSince1970 + cooldown
    }

    /// Called when the user acts on a session (sends an instruction) before the
    /// OS was ever asked: the prompt may be offered without a cold-launch nag,
    /// subject to progressive backoff after each dismissal.
    func offerPermissionPromptIfNeeded() {
        guard dependencies.preferences.alertsEnabled,
              !dependencies.preferences.hasRequestedAuthorization,
              state.authorization == .notDetermined
        else { return }
        let now = dependencies.clock().timeIntervalSince1970
        guard now >= dependencies.preferences.permissionPromptNextEligibleAt else { return }
        showsPermissionPrompt = true
    }

    // MARK: - Actions

    private func makeActions() -> NotificationSettingsActions {
        NotificationSettingsActions(
            setAlertsEnabled: { [weak self] value in self?.setAlertsEnabled(value) },
            setApprovalsEnabled: { [weak self] value in self?.setApprovalsEnabled(value) },
            setCompletionEnabled: { [weak self] value in self?.setCompletionEnabled(value) },
            setLiveActivitiesEnabled: { [weak self] value in
                self?.setLiveActivitiesEnabled(value)
            },
            setHidesTitleOnLockScreen: { [weak self] value in
                self?.setHidesTitleOnLockScreen(value)
            },
            requestAuthorization: { [weak self] in self?.requestAuthorization() },
            openSystemSettings: { [weak self] in self?.dependencies.openSystemSettings() }
        )
    }

    private func setAlertsEnabled(_ enabled: Bool) {
        dependencies.preferences.alertsEnabled = enabled
        if enabled,
           !dependencies.preferences.hasRequestedAuthorization,
           state.authorization == .notDetermined {
            showsPermissionPrompt = true
        } else if !enabled {
            showsPermissionPrompt = false
        }
        preferencesDidChange()
    }

    private func setApprovalsEnabled(_ enabled: Bool) {
        dependencies.preferences.approvalsEnabled = enabled
        preferencesDidChange()
    }

    private func setCompletionEnabled(_ enabled: Bool) {
        dependencies.preferences.completionEnabled = enabled
        preferencesDidChange()
    }

    private func setLiveActivitiesEnabled(_ enabled: Bool) {
        dependencies.preferences.liveActivitiesEnabled = enabled
        preferencesDidChange()
    }

    private func setHidesTitleOnLockScreen(_ hidden: Bool) {
        dependencies.preferences.hidesTitleOnLockScreen = hidden
        preferencesDidChange()
    }

    private func requestAuthorization() {
        showsPermissionPrompt = false
        Task { @MainActor [weak self] in
            guard let self else { return }
            _ = await self.dependencies.requestAuthorization()
            self.dependencies.preferences.hasRequestedAuthorization = true
            self.showsPermissionPrompt = false
            await self.refresh()
            self.dependencies.onChange()
        }
    }

    private func preferencesDidChange() {
        refreshPreferences()
        dependencies.onChange()
    }

    private func refreshPreferences() {
        let preferences = dependencies.preferences
        state.alertsEnabled = preferences.alertsEnabled
        state.approvalsEnabled = preferences.approvalsEnabled
        state.completionEnabled = preferences.completionEnabled
        state.liveActivitiesEnabled = preferences.liveActivitiesEnabled
        state.hidesTitleOnLockScreen = preferences.hidesTitleOnLockScreen
    }

    // MARK: - System state mapping

    /// Provisional and ephemeral authorization deliver notifications, so they
    /// project as authorized; the OS reports device-policy restrictions as
    /// denied, keeping the page's explanation to states the user can act on.
    static func authorizationState(
        from status: UNAuthorizationStatus
    ) -> NotificationAuthorizationState {
        switch status {
        case .notDetermined:
            return .notDetermined
        case .authorized, .provisional, .ephemeral:
            return .authorized
        case .denied:
            return .denied
        @unknown default:
            return .denied
        }
    }

    /// Unsupported wins over disabled: a platform that can never render Live
    /// Activities must not tell the user to change a system switch.
    static func liveActivitySystemState(
        supported: Bool,
        enabled: Bool
    ) -> LiveActivitySystemState {
        guard supported else { return .unsupported }
        return enabled ? .available : .systemDisabled
    }
}
