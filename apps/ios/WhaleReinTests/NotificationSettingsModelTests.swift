// Notification settings model: value state mirrors the preference store, the
// first-run prompt only appears when the OS has not been asked, and every action
// writes through to the platform seam.

import Foundation
import UserNotifications
import XCTest
@testable import WhaleRein

@MainActor
final class NotificationSettingsModelTests: XCTestCase {
    private var suiteName: String!
    private var preferences: NotificationPreferencesStore!
    private var requestCount = 0
    private var onChangeCount = 0
    private var openSystemSettingsCount = 0
    private var authorizationStatus: UNAuthorizationStatus = .authorized
    private var liveActivitiesEnabled = true
    private var liveActivitiesSupported = true
    private var now = Date(timeIntervalSince1970: 1_700_000_000)
    private var model: NotificationSettingsModel!

    override func setUp() {
        super.setUp()
        suiteName = "whalerein.tests.settings.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName) ?? .standard
        defaults.removePersistentDomain(forName: suiteName)
        preferences = NotificationPreferencesStore(defaults: defaults)
        requestCount = 0
        onChangeCount = 0
        openSystemSettingsCount = 0
        authorizationStatus = .authorized
        liveActivitiesEnabled = true
        liveActivitiesSupported = true
        now = Date(timeIntervalSince1970: 1_700_000_000)
        model = makeModel()
    }

    override func tearDown() {
        UserDefaults(suiteName: suiteName)?.removePersistentDomain(forName: suiteName)
        suiteName = nil
        preferences = nil
        model = nil
        super.tearDown()
    }

    private func makeModel() -> NotificationSettingsModel {
        NotificationSettingsModel(dependencies: NotificationSettingsModel.Dependencies(
            preferences: preferences,
            authorizationStatus: { [unowned self] in self.authorizationStatus },
            requestAuthorization: { [unowned self] in
                self.requestCount += 1
                return self.authorizationStatus != .denied
            },
            liveActivitiesSystemEnabled: { [unowned self] in self.liveActivitiesEnabled },
            liveActivitiesSupported: { [unowned self] in self.liveActivitiesSupported },
            openSystemSettings: { [unowned self] in self.openSystemSettingsCount += 1 },
            onChange: { [unowned self] in self.onChangeCount += 1 },
            clock: { [unowned self] in self.now }
        ))
    }

    func testInitialStateMirrorsPreferences() {
        XCTAssertEqual(
            model.state,
            NotificationSettingsState(
                alertsEnabled: true,
                approvalsEnabled: true,
                completionEnabled: true,
                liveActivitiesEnabled: true,
                hidesTitleOnLockScreen: false,
                authorization: .notDetermined,
                liveActivitySystem: .available
            )
        )
        XCTAssertFalse(model.showsPermissionPrompt)
    }

    func testHideTitleToggleStaysAvailableWhileLiveActivitiesAreOn() {
        func state(
            alerts: Bool,
            liveActivities: Bool,
            liveActivitySystem: LiveActivitySystemState
        ) -> NotificationSettingsState {
            NotificationSettingsState(
                alertsEnabled: alerts,
                approvalsEnabled: alerts,
                completionEnabled: alerts,
                liveActivitiesEnabled: liveActivities,
                hidesTitleOnLockScreen: false,
                authorization: .authorized,
                liveActivitySystem: liveActivitySystem
            )
        }

        // The flag also hides the Live Activity title, so turning alerts off
        // must not lock the privacy control while a Live Activity can show one.
        XCTAssertTrue(
            state(alerts: false, liveActivities: true, liveActivitySystem: .available)
                .hidesTitleToggleEnabled
        )
        XCTAssertTrue(
            state(alerts: false, liveActivities: true, liveActivitySystem: .systemDisabled)
                .hidesTitleToggleEnabled,
            "the preference still applies once the user re-enables Live Activities in Settings"
        )
        // A platform that can never render a Live Activity has nothing to hide.
        XCTAssertFalse(
            state(alerts: false, liveActivities: true, liveActivitySystem: .unsupported)
                .hidesTitleToggleEnabled
        )
        XCTAssertTrue(
            state(alerts: true, liveActivities: false, liveActivitySystem: .unsupported)
                .hidesTitleToggleEnabled
        )
        XCTAssertFalse(
            state(alerts: false, liveActivities: false, liveActivitySystem: .available)
                .hidesTitleToggleEnabled
        )
    }

    func testEnablingMasterSwitchOffersFirstRunPrompt() {
        model.actions.setAlertsEnabled(true)
        XCTAssertTrue(model.showsPermissionPrompt)

        model.dismissPermissionPrompt()
        XCTAssertFalse(model.showsPermissionPrompt)
    }

    func testDeniedAuthorizationProjectsAlertSwitchesOffAndLocksThem() {
        func state(
            authorization: NotificationAuthorizationState,
            alerts: Bool = true,
            approvals: Bool = true,
            completion: Bool = true,
            liveActivities: Bool = true,
            liveActivitySystem: LiveActivitySystemState = .available
        ) -> NotificationSettingsState {
            NotificationSettingsState(
                alertsEnabled: alerts,
                approvalsEnabled: approvals,
                completionEnabled: completion,
                liveActivitiesEnabled: liveActivities,
                hidesTitleOnLockScreen: false,
                authorization: authorization,
                liveActivitySystem: liveActivitySystem
            )
        }

        // Denied: the stored preferences stay on, but the page must not read
        // "on" while the OS silently drops every alert. All alert switches
        // render off and locked.
        let denied = state(authorization: .denied)
        XCTAssertTrue(denied.alertsEnabled, "the stored preference survives the projection")
        XCTAssertFalse(denied.notificationAlertsInEffect)
        XCTAssertFalse(denied.alertsSwitchOn)
        XCTAssertFalse(denied.approvalsSwitchOn)
        XCTAssertFalse(denied.completionSwitchOn)
        XCTAssertFalse(denied.childAlertSwitchesEnabled)

        // Authorized and not-determined keep the stored preferences visible and
        // editable (notDetermined still offers the one-time enable action).
        for authorization in [NotificationAuthorizationState.authorized, .notDetermined] {
            let effective = state(authorization: authorization)
            XCTAssertTrue(effective.notificationAlertsInEffect)
            XCTAssertTrue(effective.alertsSwitchOn)
            XCTAssertTrue(effective.approvalsSwitchOn)
            XCTAssertTrue(effective.completionSwitchOn)
            XCTAssertTrue(effective.childAlertSwitchesEnabled)
        }

        // A master switch the user turned off keeps its children locked while
        // still showing their stored preference, as before.
        let masterOff = state(authorization: .authorized, alerts: false)
        XCTAssertFalse(masterOff.alertsSwitchOn)
        XCTAssertTrue(masterOff.approvalsSwitchOn)
        XCTAssertFalse(masterOff.childAlertSwitchesEnabled)

        // Live Activity: only an available system capability is interactive;
        // system-disabled and unsupported both render its switch disabled.
        XCTAssertTrue(
            state(authorization: .authorized, liveActivitySystem: .available)
                .liveActivitySwitchEnabled
        )
        XCTAssertFalse(
            state(authorization: .authorized, liveActivitySystem: .systemDisabled)
                .liveActivitySwitchEnabled
        )
        XCTAssertFalse(
            state(authorization: .authorized, liveActivitySystem: .unsupported)
                .liveActivitySwitchEnabled
        )
    }

    func testPromptNeverAppearsForAlreadyRequestedAuthorization() {
        preferences.hasRequestedAuthorization = true
        model.actions.setAlertsEnabled(true)
        XCTAssertFalse(model.showsPermissionPrompt)
    }

    func testChildTogglesWriteThroughToPreferences() {
        model.actions.setApprovalsEnabled(false)
        XCTAssertFalse(preferences.approvalsEnabled)
        XCTAssertFalse(model.state.approvalsEnabled)

        model.actions.setCompletionEnabled(false)
        XCTAssertFalse(preferences.completionEnabled)
        XCTAssertFalse(model.state.completionEnabled)

        model.actions.setHidesTitleOnLockScreen(true)
        XCTAssertTrue(preferences.hidesTitleOnLockScreen)
        XCTAssertTrue(model.state.hidesTitleOnLockScreen)
        XCTAssertGreaterThanOrEqual(onChangeCount, 3)
    }

    func testDisablingMasterSwitchClearsPrompt() {
        model.actions.setAlertsEnabled(true)
        XCTAssertTrue(model.showsPermissionPrompt)
        model.actions.setAlertsEnabled(false)
        XCTAssertFalse(model.showsPermissionPrompt)
        XCTAssertFalse(preferences.alertsEnabled)
    }

    func testLiveActivitiesToggleWritesThroughAndNotifiesRuntime() {
        model.actions.setLiveActivitiesEnabled(false)
        XCTAssertFalse(preferences.liveActivitiesEnabled)
        XCTAssertFalse(model.state.liveActivitiesEnabled)
        XCTAssertEqual(onChangeCount, 1)
    }

    func testRefreshReadsSystemAuthorizationState() async {
        authorizationStatus = .denied
        liveActivitiesEnabled = false
        await model.refresh()
        XCTAssertEqual(model.state.authorization, .denied)
        XCTAssertEqual(model.state.liveActivitySystem, .systemDisabled)

        authorizationStatus = .authorized
        liveActivitiesEnabled = true
        await model.refresh()
        XCTAssertEqual(model.state.authorization, .authorized)
        XCTAssertEqual(model.state.liveActivitySystem, .available)
    }

    func testRefreshDistinguishesUnsupportedFromSystemDisabledLiveActivities() async {
        liveActivitiesSupported = false
        liveActivitiesEnabled = false
        await model.refresh()
        XCTAssertEqual(model.state.liveActivitySystem, .unsupported)

        liveActivitiesSupported = true
        liveActivitiesEnabled = false
        await model.refresh()
        XCTAssertEqual(model.state.liveActivitySystem, .systemDisabled)
    }

    func testAuthorizationMappingCoversEverySystemStatus() {
        XCTAssertEqual(
            NotificationSettingsModel.authorizationState(from: .notDetermined),
            .notDetermined
        )
        XCTAssertEqual(
            NotificationSettingsModel.authorizationState(from: .authorized),
            .authorized
        )
        XCTAssertEqual(
            NotificationSettingsModel.authorizationState(from: .provisional),
            .authorized
        )
        XCTAssertEqual(
            NotificationSettingsModel.authorizationState(from: .ephemeral),
            .authorized
        )
        XCTAssertEqual(
            NotificationSettingsModel.authorizationState(from: .denied),
            .denied
        )
    }

    func testLiveActivitySystemMappingPrefersUnsupported() {
        XCTAssertEqual(
            NotificationSettingsModel.liveActivitySystemState(
                supported: false,
                enabled: true
            ),
            .unsupported
        )
        XCTAssertEqual(
            NotificationSettingsModel.liveActivitySystemState(
                supported: true,
                enabled: false
            ),
            .systemDisabled
        )
        XCTAssertEqual(
            NotificationSettingsModel.liveActivitySystemState(
                supported: true,
                enabled: true
            ),
            .available
        )
    }

    func testRequestAuthorizationMovesNotDeterminedToAuthorized() async {
        authorizationStatus = .notDetermined
        await model.refresh()
        XCTAssertEqual(model.state.authorization, .notDetermined)

        authorizationStatus = .authorized
        model.actions.requestAuthorization()
        for _ in 0..<20 where model.state.authorization != .authorized {
            await Task.yield()
        }
        XCTAssertEqual(model.state.authorization, .authorized)
    }

    func testRequestAuthorizationRecordsTheRequestAndClearsThePrompt() async {
        requestCount = 0
        model.actions.requestAuthorization()
        // The action starts a MainActor task; yield until it settles.
        for _ in 0..<10 where requestCount == 0 {
            await Task.yield()
        }
        for _ in 0..<10 where !preferences.hasRequestedAuthorization {
            await Task.yield()
        }

        XCTAssertEqual(requestCount, 1)
        XCTAssertTrue(preferences.hasRequestedAuthorization)
        XCTAssertFalse(model.showsPermissionPrompt)
        XCTAssertGreaterThanOrEqual(onChangeCount, 1)
    }

    func testOpenSystemSettingsCallsInjectedOpener() {
        model.actions.openSystemSettings()
        XCTAssertEqual(openSystemSettingsCount, 1)
    }

    func testOfferPromptRequiresEnabledMasterAndUnrequestedAuthorization() {
        model.offerPermissionPromptIfNeeded()
        XCTAssertTrue(model.showsPermissionPrompt)

        model.dismissPermissionPrompt()
        preferences.hasRequestedAuthorization = true
        model.offerPermissionPromptIfNeeded()
        XCTAssertFalse(model.showsPermissionPrompt)
    }

    func testDismissingPromptAppliesProgressiveBackoffAndNeverDoubleCounts() {
        let expectedIntervals: [TimeInterval] = [
            24 * 3600,
            3 * 24 * 3600,
            7 * 24 * 3600,
            30 * 24 * 3600,
            30 * 24 * 3600,
        ]

        for (index, interval) in expectedIntervals.enumerated() {
            model.offerPermissionPromptIfNeeded()
            XCTAssertTrue(model.showsPermissionPrompt, "should show on attempt \(index + 1)")

            // Calling dismiss twice (e.g. "Not Now" button + SwiftUI sheet onDismiss)
            // must only record one dismissal.
            model.dismissPermissionPrompt()
            model.dismissPermissionPrompt()
            XCTAssertEqual(preferences.permissionPromptDismissCount, index + 1)

            // Immediately and just before cooldown expiry: must NOT re-prompt.
            model.offerPermissionPromptIfNeeded()
            XCTAssertFalse(model.showsPermissionPrompt)

            now = now.addingTimeInterval(interval - 1)
            model.offerPermissionPromptIfNeeded()
            XCTAssertFalse(model.showsPermissionPrompt)

            // Once cooldown expires: eligible again.
            now = now.addingTimeInterval(1)
        }
    }

    func testRefreshSyncsSystemAuthorizedStatusAndSuppressesPrompt() async {
        authorizationStatus = .authorized
        await model.refresh()

        XCTAssertTrue(preferences.hasRequestedAuthorization)
        model.offerPermissionPromptIfNeeded()
        XCTAssertFalse(model.showsPermissionPrompt)
    }

    func testAllowDismissalDoesNotRecordBackoff() {
        model.offerPermissionPromptIfNeeded()
        XCTAssertTrue(model.showsPermissionPrompt)

        model.dismissPermissionPrompt(recordBackoff: false)
        XCTAssertEqual(preferences.permissionPromptDismissCount, 0)
        XCTAssertEqual(preferences.permissionPromptNextEligibleAt, 0)
    }
}
