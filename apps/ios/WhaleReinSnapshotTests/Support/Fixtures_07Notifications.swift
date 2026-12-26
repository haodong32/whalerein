// Deterministic fixtures for the Phase 1 notification / Live Activity golden
// snapshots (bucket `07-settings`).
//
// Everything is value-driven so the rendered frames never depend on the live
// `NotificationSettingsModel` runtime, ActivityKit, UserNotifications, the wall
// clock or an animation:
//
//   - `NotificationSettingsView` takes one `NotificationSettingsState` plus a
//     `NotificationSettingsActions` value, so each page state is a plain value.
//   - `NotificationPermissionPromptView` takes its two outcomes as closures.
//   - `SessionLiveActivityDisplayModel` is the resolved value every Live Activity
//     form factor renders. The elapsed timer is pinned with
//     `staticElapsedText: "02:18"` (derived from `startedAt = fixedNow - 138s`)
//     so the `Text(timerInterval:)` path never advances between runs.
//
// The phase labels mirror the widget target's own catalog (`phaseRunning`,
// `phaseApproval`, `phaseQuestion`, `phaseCompleted`, `phaseFailed`). Those keys
// live in the widget bundle, which is not linked into the app module, so the
// values are inlined here rather than looked up: the content views under test
// take already-localized labels by design.
//
// No product code or L10n catalog is edited; this file only builds values.

import Foundation
import SwiftUI
import WhaleReinMobile

@testable import WhaleRein

// MARK: - Notification settings + permission prompt

@MainActor
enum NotificationSettingsBucketFixtures {
    // MARK: Canvases (fixed by the Phase 1 spec, section 5.2)

    /// The settings page is a full iPhone screen (default harness canvas).
    static let settingsCanvas = CGSize(width: 393, height: 852)
    /// At accessibility text sizes the settings form grows taller than the
    /// screen; this canvas covers the full denied-state content so one golden
    /// locks every row, footnote and action without scrolling.
    static let settingsLargeFontCanvas = CGSize(width: 393, height: 1750)
    /// The first-run prompt is a medium sheet; the canvas covers its content.
    static let promptCanvas = CGSize(width: 393, height: 400)
    /// At accessibility text sizes the prompt is presented as a large,
    /// scrollable sheet; this canvas covers its full-height content.
    static let promptLargeFontCanvas = CGSize(width: 393, height: 760)
    /// The same large sheet at the largest accessibility size (AX5): the copy
    /// and both actions wrap instead of truncating, and the scrollable content
    /// is taller than a device sheet.
    static let promptAX5Canvas = CGSize(width: 393, height: 1200)
    static let lockScreenCanvas = CGSize(width: 360, height: 140)
    static let expandedCanvas = CGSize(width: 360, height: 160)
    /// The expanded island's bottom content alone, which is what the widget's
    /// `.bottom` region renders and where its VoiceOver element lives.
    static let expandedContentCanvas = CGSize(width: 360, height: 160)
    static let compactCanvas = CGSize(width: 210, height: 44)

    // MARK: Page states

    /// Every preference on, no OS permission problem.
    static let allEnabledState = NotificationSettingsState(
        alertsEnabled: true,
        approvalsEnabled: true,
        completionEnabled: true,
        liveActivitiesEnabled: true,
        hidesTitleOnLockScreen: false,
        authorization: .authorized,
        liveActivitySystem: .available
    )

    /// Master and child switches off; the child rows render disabled.
    static let allDisabledState = NotificationSettingsState(
        alertsEnabled: false,
        approvalsEnabled: false,
        completionEnabled: false,
        liveActivitiesEnabled: false,
        hidesTitleOnLockScreen: false,
        authorization: .authorized,
        liveActivitySystem: .available
    )

    /// Alerts off while Live Activities stay on: the lock-screen title privacy
    /// switch also hides the Live Activity title, so it must remain enabled.
    static let alertsOffLiveActivityOnState = NotificationSettingsState(
        alertsEnabled: false,
        approvalsEnabled: false,
        completionEnabled: false,
        liveActivitiesEnabled: true,
        hidesTitleOnLockScreen: false,
        authorization: .authorized,
        liveActivitySystem: .available
    )

    /// The OS was never asked: the page must not pretend alerts work, so it
    /// offers the one-time enable action instead of the system deep link.
    static let notYetAuthorizedState = NotificationSettingsState(
        alertsEnabled: true,
        approvalsEnabled: true,
        completionEnabled: true,
        liveActivitiesEnabled: true,
        hidesTitleOnLockScreen: false,
        authorization: .notDetermined,
        liveActivitySystem: .available
    )

    /// The platform cannot render Live Activities at all (for example Catalyst):
    /// the toggle is disabled and the copy distinguishes this from a system
    /// switch the user could change.
    static let liveActivityUnsupportedState = NotificationSettingsState(
        alertsEnabled: true,
        approvalsEnabled: true,
        completionEnabled: true,
        liveActivitiesEnabled: true,
        hidesTitleOnLockScreen: false,
        authorization: .authorized,
        liveActivitySystem: .unsupported
    )

    /// The user granted the in-app preferences but both system permissions are
    /// denied: the page renders both denial footnotes and their "Open Settings"
    /// buttons. Both denials are shown together so one baseline locks the two
    /// footnote variants and does not grow the state matrix.
    static let systemPermissionDeniedState = NotificationSettingsState(
        alertsEnabled: true,
        approvalsEnabled: true,
        completionEnabled: true,
        liveActivitiesEnabled: true,
        hidesTitleOnLockScreen: false,
        authorization: .denied,
        liveActivitySystem: .systemDisabled
    )

    /// No-op action seams: toggles/buttons are never tapped by a snapshot run.
    static let noopActions = NotificationSettingsActions(
        setAlertsEnabled: { _ in },
        setApprovalsEnabled: { _ in },
        setCompletionEnabled: { _ in },
        setLiveActivitiesEnabled: { _ in },
        setHidesTitleOnLockScreen: { _ in },
        requestAuthorization: {},
        openSystemSettings: {}
    )

    /// The pushed notifications page, wrapped in the `NavigationStack` the real
    /// settings sheet provides (so the inline title is part of the frame).
    static func settingsView(state: NotificationSettingsState) -> some View {
        NavigationStack {
            NotificationSettingsView(state: state, actions: noopActions)
        }
    }

    /// The first-run permission prompt sheet content. The system sheet chrome is
    /// not part of the rendering layer, so the prompt is captured as its own
    /// sheet canvas (matching how bucket 07 locks the confirmation copy).
    static func permissionPromptView() -> some View {
        NotificationPermissionPromptView(
            onAllow: {},
            onNotNow: {}
        )
    }

    /// The prompt at the largest accessibility text size. The harness's
    /// `largeFont` variant pins `.accessibility3`; AX5 needs an explicit
    /// environment override so the golden exercises the largest layout.
    static func permissionPromptViewAX5() -> some View {
        permissionPromptView()
            .environment(\.dynamicTypeSize, .accessibility5)
    }

    // MARK: Settings-screen injection

    /// A deterministic `NotificationSettingsModel` for the two existing settings
    /// screen fixtures. The screen only needs the model to be non-nil so the new
    /// `settings.notifications` row is rendered; every value is read from a
    /// dedicated `UserDefaults` suite that is written explicitly before init, so
    /// the row's presence (and the model state) never depends on simulator state.
    static func screenNotificationSettingsModel() -> NotificationSettingsModel {
        let defaults = UserDefaults(suiteName: "whalerein.snapshot.07.notifications")
            ?? .standard
        let preferences = NotificationPreferencesStore(defaults: defaults)
        preferences.alertsEnabled = true
        preferences.approvalsEnabled = true
        preferences.completionEnabled = true
        preferences.liveActivitiesEnabled = true
        preferences.hidesTitleOnLockScreen = false
        preferences.hasRequestedAuthorization = true
        return NotificationSettingsModel(
            dependencies: NotificationSettingsModel.Dependencies(
                preferences: preferences,
                authorizationStatus: { .authorized },
                requestAuthorization: { true },
                liveActivitiesSystemEnabled: { true },
                liveActivitiesSupported: { true },
                openSystemSettings: {},
                onChange: {}
            )
        )
    }

    // MARK: - Live Activity display values

    /// 138 s before the fixed clock: `02:18` on the elapsed label.
    static let elapsedSeconds: TimeInterval = -138
    static let staticElapsedText = "02:18"
    /// English value of the widget catalog's `staleHint` (the widget bundle
    /// localizes the real string; the shared views take it pre-localized).
    static let staleHint = "Tap to refresh"

    static let sessionTitle = "Fix flaky checkout tests"
    static let hostLabel = "Studio Mac"
    static let workspaceLabel = "whalerein"
    static let agentLabel = "Builder"

    /// Phase labels mirror the widget catalog values (see the file header).
    static func phaseLabel(for phase: SessionActivityPhaseValue) -> String {
        switch phase {
        case .running: return "Running"
        case .awaitingApproval: return "Needs approval"
        case .awaitingQuestion: return "Needs input"
        case .completed: return "Completed"
        case .failed: return "Failed"
        }
    }

    /// App-catalog pending format (`notifications.pending.format` = "%lld pending").
    static func pendingLabel(for phase: SessionActivityPhaseValue) -> String? {
        switch phase {
        case .awaitingApproval:
            return String(format: L10n.notificationsPendingCountFormat.string, Int64(2))
        case .awaitingQuestion:
            return String(format: L10n.notificationsPendingCountFormat.string, Int64(1))
        case .running, .completed, .failed:
            return nil
        }
    }

    /// The resolved value every form factor renders. `hidesTitleOnLockScreen`
    /// selects the privacy-hidden presentation.
    static func displayModel(
        phase: SessionActivityPhaseValue,
        hidesTitleOnLockScreen: Bool = false,
        stale: Bool = false
    ) -> SessionActivityDisplayModel {
        let phaseLabel = phaseLabel(for: phase)
        let pendingLabel = pendingLabel(for: phase)
        let staleLabel = stale ? staleHint : nil
        return SessionActivityDisplayModel(
            phase: phase,
            title: sessionTitle,
            hostLabel: hostLabel,
            workspaceLabel: workspaceLabel,
            agentLabel: agentLabel,
            phaseLabel: phaseLabel,
            pendingLabel: pendingLabel,
            startedAt: SnapshotFixtures.fixedNow.addingTimeInterval(elapsedSeconds),
            hidesTitleOnLockScreen: hidesTitleOnLockScreen,
            staticElapsedText: staticElapsedText,
            staleLabel: staleLabel
        )
    }

    // MARK: - Form factor views

    static func lockScreenView(model: SessionActivityDisplayModel) -> some View {
        SessionLiveActivityLockScreenView(model: model)
    }

    static func expandedView(model: SessionActivityDisplayModel) -> some View {
        SessionLiveActivityExpandedView(model: model)
    }

    /// The widget's expanded `.bottom` region on its own: the shared view owns
    /// the expanded island's Dynamic Type clamp and VoiceOver element.
    static func expandedBottomView(model: SessionActivityDisplayModel) -> some View {
        SessionLiveActivityExpandedBottomView(model: model)
            .padding(12)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .center)
            .background(Color(uiColor: .systemBackground))
    }

    /// The compact presentation is split across the island's leading and
    /// trailing regions; both are rendered side by side so one frame locks the
    /// full compact content (brand mark + phase dot, then the timer, pending
    /// count or terminal symbol).
    static func compactView(model: SessionActivityDisplayModel) -> some View {
        CompactPlacementsView(model: model)
    }
}

// MARK: - Compact placement composite

/// Renders the leading and trailing compact regions as they appear either side
/// of the Dynamic Island cutout. The island itself (black pill, camera housing)
/// is system chrome outside the content views under test, so it is not drawn.
struct CompactPlacementsView: View {
    let model: SessionActivityDisplayModel

    var body: some View {
        HStack(spacing: 0) {
            SessionLiveActivityCompactView(model: model, placement: .leading)
            Spacer(minLength: 0)
            SessionLiveActivityCompactView(model: model, placement: .trailing)
        }
        .padding(.horizontal, 14)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(uiColor: .systemBackground))
    }
}
