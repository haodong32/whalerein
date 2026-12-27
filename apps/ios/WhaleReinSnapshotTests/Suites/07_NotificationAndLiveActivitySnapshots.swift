// Bucket `07-settings`, Phase 1 additions: the notification settings page, the
// first-run permission prompt, and the shared Live Activity content views.
//
// Every class is prefixed `Bucket07NotificationAndLiveActivity` so one run
// selects the whole Phase 1 surface with
// `--only Bucket07NotificationAndLiveActivity`, while each component group can
// still be re-recorded on its own (`--only Bucket07NotificationAndLiveActivityLockScreen`).
// One snapshot per test method; views are value-driven through
// `Support/Fixtures_07Notifications.swift`, so no model, ActivityKit, OS
// permission state, wall clock or animation participates in the render.
//
// Variant matrix from the Phase 1 spec (section 5.2): every state in
// `iphone_light` + `iphone_dark`; the core live-activity states
// (`running`, `awaiting-approval`, `completed`) also in
// `iphone_light_largefont`. Canvases are fixed: lock screen 360x140, expanded
// island 360x160, compact island 210x44.
//
// The shared Live Activity views clamp Dynamic Type at `.accessibility1` to
// fit the fixed Lock Screen / Dynamic Island canvases, so `largefont` captures
// the clamped layout. The expanded `.bottom` content has its own golden because
// the widget renders it directly (outside any composite clamp). The
// notification settings page gets a taller `largefont` canvas covering the
// full denied state, and the permission prompt has an AX5 capture via an
// explicit environment override (the harness `largefont` variant is AX3).

import SwiftUI
import XCTest

@testable import WhaleRein

// MARK: - Notification settings page

@MainActor
final class Bucket07NotificationAndLiveActivitySettingsSnapshots: XCTestCase {
    func test_allEnabled() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.settingsView(
                state: NotificationSettingsBucketFixtures.allEnabledState
            ),
            bucket: .settings,
            kind: .component,
            component: "notification-settings",
            state: "all-enabled",
            canvas: NotificationSettingsBucketFixtures.settingsCanvas
        )
    }

    func test_allDisabled() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.settingsView(
                state: NotificationSettingsBucketFixtures.allDisabledState
            ),
            bucket: .settings,
            kind: .component,
            component: "notification-settings",
            state: "all-disabled",
            canvas: NotificationSettingsBucketFixtures.settingsCanvas
        )
    }

    func test_systemPermissionDenied() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.settingsView(
                state: NotificationSettingsBucketFixtures.systemPermissionDeniedState
            ),
            bucket: .settings,
            kind: .component,
            component: "notification-settings",
            state: "system-permission-denied",
            canvas: NotificationSettingsBucketFixtures.settingsCanvas
        )
    }

    func test_allEnabled_dark() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.settingsView(
                state: NotificationSettingsBucketFixtures.allEnabledState
            ),
            bucket: .settings,
            kind: .component,
            component: "notification-settings",
            state: "all-enabled",
            variant: .dark,
            canvas: NotificationSettingsBucketFixtures.settingsCanvas
        )
    }

    func test_allDisabled_dark() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.settingsView(
                state: NotificationSettingsBucketFixtures.allDisabledState
            ),
            bucket: .settings,
            kind: .component,
            component: "notification-settings",
            state: "all-disabled",
            variant: .dark,
            canvas: NotificationSettingsBucketFixtures.settingsCanvas
        )
    }

    func test_systemPermissionDenied_dark() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.settingsView(
                state: NotificationSettingsBucketFixtures.systemPermissionDeniedState
            ),
            bucket: .settings,
            kind: .component,
            component: "notification-settings",
            state: "system-permission-denied",
            variant: .dark,
            canvas: NotificationSettingsBucketFixtures.settingsCanvas
        )
    }

    /// The longest settings state at an accessibility text size: every toggle
    /// label wraps, the footnotes and both denied-state "Open Settings" actions
    /// stay fully visible, and the form is captured at its full height.
    func test_systemPermissionDenied_largeFont() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.settingsView(
                state: NotificationSettingsBucketFixtures.systemPermissionDeniedState
            ),
            bucket: .settings,
            kind: .component,
            component: "notification-settings",
            state: "system-permission-denied",
            variant: .largeFont,
            canvas: NotificationSettingsBucketFixtures.settingsLargeFontCanvas
        )
    }

    /// Alerts off while Live Activities stay on: the lock-screen title privacy
    /// control stays enabled because it also hides the Live Activity title.
    func test_alertsOffLiveActivityOn() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.settingsView(
                state: NotificationSettingsBucketFixtures.alertsOffLiveActivityOnState
            ),
            bucket: .settings,
            kind: .component,
            component: "notification-settings",
            state: "alerts-off-live-activity-on",
            canvas: NotificationSettingsBucketFixtures.settingsCanvas
        )
    }

    func test_alertsOffLiveActivityOn_dark() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.settingsView(
                state: NotificationSettingsBucketFixtures.alertsOffLiveActivityOnState
            ),
            bucket: .settings,
            kind: .component,
            component: "notification-settings",
            state: "alerts-off-live-activity-on",
            variant: .dark,
            canvas: NotificationSettingsBucketFixtures.settingsCanvas
        )
    }

    /// The OS has not asked yet: the page explains it and offers the one-time
    /// enable action instead of a system-settings button.
    func test_notYetAuthorized() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.settingsView(
                state: NotificationSettingsBucketFixtures.notYetAuthorizedState
            ),
            bucket: .settings,
            kind: .component,
            component: "notification-settings",
            state: "not-yet-authorized",
            canvas: NotificationSettingsBucketFixtures.settingsCanvas
        )
    }

    func test_notYetAuthorized_dark() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.settingsView(
                state: NotificationSettingsBucketFixtures.notYetAuthorizedState
            ),
            bucket: .settings,
            kind: .component,
            component: "notification-settings",
            state: "not-yet-authorized",
            variant: .dark,
            canvas: NotificationSettingsBucketFixtures.settingsCanvas
        )
    }

    /// The platform cannot render Live Activities: the toggle is disabled and the
    /// copy is distinct from "disabled in Settings".
    func test_liveActivityUnsupported() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.settingsView(
                state: NotificationSettingsBucketFixtures.liveActivityUnsupportedState
            ),
            bucket: .settings,
            kind: .component,
            component: "notification-settings",
            state: "live-activity-unsupported",
            canvas: NotificationSettingsBucketFixtures.settingsCanvas
        )
    }

    func test_liveActivityUnsupported_dark() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.settingsView(
                state: NotificationSettingsBucketFixtures.liveActivityUnsupportedState
            ),
            bucket: .settings,
            kind: .component,
            component: "notification-settings",
            state: "live-activity-unsupported",
            variant: .dark,
            canvas: NotificationSettingsBucketFixtures.settingsCanvas
        )
    }
}

// MARK: - First-run permission prompt

@MainActor
final class Bucket07NotificationAndLiveActivityPermissionPromptSnapshots: XCTestCase {
    private func parentNotificationsSettings() -> some View {
        NotificationSettingsBucketFixtures.settingsView(
            state: NotificationSettingsBucketFixtures.notYetAuthorizedState
        )
    }

    func test_default() {
        assertSnapshotSheet(
            background: parentNotificationsSettings(),
            sheet: NotificationSettingsBucketFixtures.permissionPromptView(),
            detent: .fitted,
            showGrabber: true,
            bucket: .settings,
            component: "notification-permission-prompt",
            state: "default"
        )
    }

    func test_default_dark() {
        assertSnapshotSheet(
            background: parentNotificationsSettings(),
            sheet: NotificationSettingsBucketFixtures.permissionPromptView(),
            detent: .fitted,
            showGrabber: true,
            bucket: .settings,
            component: "notification-permission-prompt",
            state: "default",
            variant: .dark
        )
    }

    /// Accessibility text sizes present the prompt as a large scrollable sheet
    /// so the title, body and actions wrap instead of truncating.
    func test_default_largeFont() {
        assertSnapshotSheet(
            background: parentNotificationsSettings(),
            sheet: NotificationSettingsBucketFixtures.permissionPromptView(),
            detent: .large,
            showGrabber: true,
            bucket: .settings,
            component: "notification-permission-prompt",
            state: "default",
            variant: .largeFont
        )
    }

    /// Largest accessibility text size (AX5), where the large sheet's
    /// `ScrollView` has to wrap the longest copy and both actions instead of
    /// truncating them. The fixture overrides the environment to AX5; the
    /// canvas covers the full scrollable content height beyond one screen.
    func test_default_ax5() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.permissionPromptViewAX5(),
            bucket: .settings,
            kind: .sheet,
            component: "notification-permission-prompt",
            state: "default-ax5",
            variant: .largeFont,
            canvas: NotificationSettingsBucketFixtures.promptAX5Canvas
        )
    }
}

// MARK: - Live Activity: lock screen

@MainActor
final class Bucket07NotificationAndLiveActivityLockScreenSnapshots: XCTestCase {
    private func snapshot(
        phase: SessionActivityPhaseValue,
        state: String,
        hidesTitleOnLockScreen: Bool = false,
        stale: Bool = false,
        variant: SnapshotVariant = .default
    ) {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.lockScreenView(
                model: NotificationSettingsBucketFixtures.displayModel(
                    phase: phase,
                    hidesTitleOnLockScreen: hidesTitleOnLockScreen,
                    stale: stale
                )
            ),
            bucket: .settings,
            kind: .component,
            component: "live-activity-lockscreen",
            state: state,
            variant: variant,
            canvas: NotificationSettingsBucketFixtures.lockScreenCanvas
        )
    }

    func test_running() { snapshot(phase: .running, state: "running") }
    func test_awaitingApproval() { snapshot(phase: .awaitingApproval, state: "awaiting-approval") }
    func test_awaitingQuestion() { snapshot(phase: .awaitingQuestion, state: "awaiting-question") }
    func test_completed() { snapshot(phase: .completed, state: "completed") }
    func test_failed() { snapshot(phase: .failed, state: "failed") }
    func test_privacyHidden() {
        snapshot(phase: .running, state: "privacy-hidden", hidesTitleOnLockScreen: true)
    }
    func test_stale() { snapshot(phase: .running, state: "stale", stale: true) }

    func test_running_dark() { snapshot(phase: .running, state: "running", variant: .dark) }
    func test_awaitingApproval_dark() {
        snapshot(phase: .awaitingApproval, state: "awaiting-approval", variant: .dark)
    }
    func test_awaitingQuestion_dark() {
        snapshot(phase: .awaitingQuestion, state: "awaiting-question", variant: .dark)
    }
    func test_completed_dark() { snapshot(phase: .completed, state: "completed", variant: .dark) }
    func test_failed_dark() { snapshot(phase: .failed, state: "failed", variant: .dark) }
    func test_privacyHidden_dark() {
        snapshot(
            phase: .running,
            state: "privacy-hidden",
            hidesTitleOnLockScreen: true,
            variant: .dark
        )
    }
    func test_stale_dark() {
        snapshot(phase: .running, state: "stale", stale: true, variant: .dark)
    }

    func test_running_largeFont() {
        snapshot(phase: .running, state: "running", variant: .largeFont)
    }
    func test_awaitingApproval_largeFont() {
        snapshot(phase: .awaitingApproval, state: "awaiting-approval", variant: .largeFont)
    }
    func test_completed_largeFont() {
        snapshot(phase: .completed, state: "completed", variant: .largeFont)
    }
}

// MARK: - Live Activity: Dynamic Island expanded

@MainActor
final class Bucket07NotificationAndLiveActivityIslandExpandedSnapshots: XCTestCase {
    private func snapshot(
        phase: SessionActivityPhaseValue,
        state: String,
        stale: Bool = false,
        variant: SnapshotVariant = .default
    ) {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.expandedView(
                model: NotificationSettingsBucketFixtures.displayModel(
                    phase: phase,
                    stale: stale
                )
            ),
            bucket: .settings,
            kind: .component,
            component: "live-activity-island-expanded",
            state: state,
            variant: variant,
            canvas: NotificationSettingsBucketFixtures.expandedCanvas
        )
    }

    func test_running() { snapshot(phase: .running, state: "running") }
    func test_awaitingApproval() { snapshot(phase: .awaitingApproval, state: "awaiting-approval") }
    func test_completed() { snapshot(phase: .completed, state: "completed") }
    func test_stale() { snapshot(phase: .running, state: "stale", stale: true) }

    func test_running_dark() { snapshot(phase: .running, state: "running", variant: .dark) }
    func test_awaitingApproval_dark() {
        snapshot(phase: .awaitingApproval, state: "awaiting-approval", variant: .dark)
    }
    func test_completed_dark() { snapshot(phase: .completed, state: "completed", variant: .dark) }
    func test_stale_dark() {
        snapshot(phase: .running, state: "stale", stale: true, variant: .dark)
    }

    func test_running_largeFont() {
        snapshot(phase: .running, state: "running", variant: .largeFont)
    }
    func test_awaitingApproval_largeFont() {
        snapshot(phase: .awaitingApproval, state: "awaiting-approval", variant: .largeFont)
    }
    func test_completed_largeFont() {
        snapshot(phase: .completed, state: "completed", variant: .largeFont)
    }
}

// MARK: - Live Activity: expanded island bottom content

@MainActor
final class Bucket07NotificationAndLiveActivityExpandedContentSnapshots: XCTestCase {
    /// The widget's expanded `.bottom` region rendered alone. At an
    /// accessibility size an unclamped bottom content truncates its title,
    /// phase and badge, so this golden locks the shared view's own Dynamic Type
    /// clamp instead of relying on the composite's environment.
    func test_awaitingApproval_largeFont() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.expandedBottomView(
                model: NotificationSettingsBucketFixtures.displayModel(phase: .awaitingApproval)
            ),
            bucket: .settings,
            kind: .component,
            component: "live-activity-island-expanded-content",
            state: "awaiting-approval",
            variant: .largeFont,
            canvas: NotificationSettingsBucketFixtures.expandedContentCanvas
        )
    }
}

// MARK: - Live Activity: Dynamic Island compact

@MainActor
final class Bucket07NotificationAndLiveActivityIslandCompactSnapshots: XCTestCase {
    private func snapshot(
        phase: SessionActivityPhaseValue,
        state: String,
        stale: Bool = false,
        variant: SnapshotVariant = .default
    ) {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.compactView(
                model: NotificationSettingsBucketFixtures.displayModel(
                    phase: phase,
                    stale: stale
                )
            ),
            bucket: .settings,
            kind: .component,
            component: "live-activity-island-compact",
            state: state,
            variant: variant,
            canvas: NotificationSettingsBucketFixtures.compactCanvas
        )
    }

    func test_running() { snapshot(phase: .running, state: "running") }
    func test_awaitingApproval() { snapshot(phase: .awaitingApproval, state: "awaiting-approval") }
    func test_completed() { snapshot(phase: .completed, state: "completed") }
    func test_stale() { snapshot(phase: .running, state: "stale", stale: true) }

    func test_running_dark() { snapshot(phase: .running, state: "running", variant: .dark) }
    func test_awaitingApproval_dark() {
        snapshot(phase: .awaitingApproval, state: "awaiting-approval", variant: .dark)
    }
    func test_completed_dark() { snapshot(phase: .completed, state: "completed", variant: .dark) }
    func test_stale_dark() {
        snapshot(phase: .running, state: "stale", stale: true, variant: .dark)
    }

    func test_running_largeFont() {
        snapshot(phase: .running, state: "running", variant: .largeFont)
    }
    func test_awaitingApproval_largeFont() {
        snapshot(phase: .awaitingApproval, state: "awaiting-approval", variant: .largeFont)
    }
    func test_completed_largeFont() {
        snapshot(phase: .completed, state: "completed", variant: .largeFont)
    }
}
