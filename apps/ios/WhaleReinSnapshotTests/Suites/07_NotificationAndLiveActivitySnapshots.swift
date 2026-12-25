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
    func test_default() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.permissionPromptView(),
            bucket: .settings,
            kind: .sheet,
            component: "notification-permission-prompt",
            state: "default",
            canvas: NotificationSettingsBucketFixtures.promptCanvas
        )
    }

    func test_default_dark() {
        assertSnapshotView(
            NotificationSettingsBucketFixtures.permissionPromptView(),
            bucket: .settings,
            kind: .sheet,
            component: "notification-permission-prompt",
            state: "default",
            variant: .dark,
            canvas: NotificationSettingsBucketFixtures.promptCanvas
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
