// Notifications and Live Activity settings page.
//
// Value-driven: the page renders one immutable state snapshot plus an actions
// value. `NotificationSettingsDestination` is the model-bound wrapper the main
// Settings page pushes; it is intentionally tiny so the rendered page stays
// fixture-friendly.
//
// The page never duplicates iOS Settings (banners, sounds, badges, Focus,
// previews). It selects which events alert the user and explains the system
// decision that gates them, so a switch cannot read "on" while the OS would
// silently drop the notification.

import SwiftUI

struct NotificationSettingsView: View {
    let state: NotificationSettingsState
    let actions: NotificationSettingsActions
    var showsPermissionPrompt: Bool = false
    var dismissPermissionPrompt: () -> Void = {}

    var body: some View {
        Form {
            notificationsSection
            liveActivitySection
        }
        .navigationTitle(L10n.settingsNotificationsTitle.key)
        .inlineNavigationTitle()
        .sheet(
            isPresented: Binding(
                get: { showsPermissionPrompt },
                set: { presented in
                    if !presented { dismissPermissionPrompt() }
                }
            )
        ) {
            NotificationPermissionPromptView(
                onAllow: actions.requestAuthorization,
                onNotNow: dismissPermissionPrompt
            )
        }
    }

    // MARK: - Notifications

    private var notificationsSection: some View {
        Section {
            Toggle(
                L10n.settingsNotificationsPush.key,
                isOn: Binding(get: { state.alertsSwitchOn }, set: actions.setAlertsEnabled)
            )
            .disabled(!state.notificationAlertsInEffect)
            .accessibilityIdentifier("settings.notifications.master")
            Toggle(
                L10n.settingsNotificationsApprovals.key,
                isOn: Binding(get: { state.approvalsSwitchOn }, set: actions.setApprovalsEnabled)
            )
            .disabled(!state.childAlertSwitchesEnabled)
            .accessibilityIdentifier("settings.notifications.approvals")
            Toggle(
                L10n.settingsNotificationsCompletion.key,
                isOn: Binding(get: { state.completionSwitchOn }, set: actions.setCompletionEnabled)
            )
            .disabled(!state.childAlertSwitchesEnabled)
            .accessibilityIdentifier("settings.notifications.completion")
            Toggle(
                L10n.settingsNotificationsHideTitle.key,
                isOn: Binding(
                    get: { state.hidesTitleOnLockScreen },
                    set: actions.setHidesTitleOnLockScreen
                )
            )
            .disabled(!state.hidesTitleToggleEnabled)
            .accessibilityIdentifier("settings.notifications.hideTitle")
            authorizationStatusRow
        } footer: {
            VStack(alignment: .leading, spacing: 4) {
                Text(L10n.settingsNotificationsSystemNote.key)
                Text(L10n.settingsNotificationsPrivacyNote.key)
            }
        }
    }

    /// Explains the system-level gate without offering an action the OS owns.
    @ViewBuilder
    private var authorizationStatusRow: some View {
        switch state.authorization {
        case .denied:
            permissionDeniedRow(
                L10n.settingsNotificationsDenied,
                identifier: "settings.notifications.denied"
            )
        case .notDetermined where state.alertsEnabled:
            VStack(alignment: .leading, spacing: 8) {
                Text(L10n.settingsNotificationsNotDetermined.key)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                Button {
                    actions.requestAuthorization()
                } label: {
                    Text(L10n.notificationsPermissionAllow.key)
                }
                .accessibilityIdentifier("settings.notifications.enable")
            }
        case .authorized, .notDetermined:
            EmptyView()
        }
    }

    // MARK: - Live Activity

    private var liveActivitySection: some View {
        Section {
            Toggle(
                L10n.settingsNotificationsLiveActivity.key,
                isOn: Binding(
                    get: { state.liveActivitiesEnabled },
                    set: actions.setLiveActivitiesEnabled
                )
            )
            .disabled(!state.liveActivitySwitchEnabled)
            .accessibilityIdentifier("settings.notifications.liveActivity")
            liveActivityStatusRow
        }
    }

    @ViewBuilder
    private var liveActivityStatusRow: some View {
        switch state.liveActivitySystem {
        case .systemDisabled where state.liveActivitiesEnabled:
            permissionDeniedRow(
                L10n.settingsNotificationsLiveActivityDenied,
                identifier: "settings.notifications.liveActivityDenied"
            )
        case .unsupported:
            statusNote(
                L10n.settingsNotificationsLiveActivityUnsupported,
                identifier: "settings.notifications.liveActivityUnsupported"
            )
        case .available, .systemDisabled:
            EmptyView()
        }
    }

    // MARK: - Rows

    private func statusNote(_ message: L10nKey, identifier: String) -> some View {
        Text(message.key)
            .font(.footnote)
            .foregroundStyle(.secondary)
            .accessibilityIdentifier(identifier)
    }

    private func permissionDeniedRow(_ message: L10nKey, identifier: String) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            statusNote(message, identifier: identifier)
            Button {
                actions.openSystemSettings()
            } label: {
                Text(L10n.settingsNotificationsOpenSystem.key)
            }
            .accessibilityIdentifier("\(identifier).openSettings")
        }
    }
}

/// Model-bound wrapper used by `SettingsView`. It extracts the model's value
/// state so the rendered page itself never depends on the model.
struct NotificationSettingsDestination: View {
    let model: NotificationSettingsModel

    var body: some View {
        NotificationSettingsView(
            state: model.state,
            actions: model.actions,
            showsPermissionPrompt: model.showsPermissionPrompt,
            dismissPermissionPrompt: { model.dismissPermissionPrompt() }
        )
        .task { await model.refresh() }
    }
}
