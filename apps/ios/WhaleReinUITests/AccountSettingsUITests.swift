// Settings account sections: typed status, default computer, scoped Cloud app
// sign-in revocation and production diagnostics entry.
//
// The fixture service supplies deterministic account/app-session state, so
// cancel/confirm scopes and instance labels are real UI evidence without a
// live Cloud deployment.

import XCTest

final class AccountSettingsUITests: WhaleReinUITestCase {
    /// Scrolls the Settings form until the element is realized. `waitFor` alone
    /// cannot see rows a lazy Form has not built yet.
    private func revealInSettings(_ identifier: String) -> XCUIElement {
        let element = self.element(identifier)
        for _ in 0..<10 {
            if element.exists { return element }
            app.swipeUp()
        }
        return waitFor(identifier)
    }

    private func openSettings() {
        launchAndOpenConversation(scenario: "conversation.cloud-account")
        tap(waitFor("conversation.settings"))
        XCTAssertTrue(app.navigationBars["Settings"].waitForExistence(timeout: 10))
    }

    func testFixtureEnvironmentIsIdentifiedInDeveloperTools() {
        openSettings()
        tap(revealInSettings("settings.developer"))
        XCTAssertTrue(waitFor("developer.tools.exitFixture").exists)
    }

    func testSettingsShowsTypedStatusAndScopedAppSessions() {
        openSettings()

        let service = revealInSettings("settings.status.service")
        XCTAssertTrue(service.label.contains("WhaleRein Cloud"))
        let account = revealInSettings("settings.status.account")
        XCTAssertTrue(account.label.contains("Signed in"))
        let device = revealInSettings("settings.status.deviceAccess")
        XCTAssertTrue(device.label.contains("Ready"))

        let current = revealInSettings("settings.appSessionScope.sess-fixture-ios")
        XCTAssertTrue(current.label.contains("This app"))
        let other = revealInSettings("settings.appSessionScope.sess-fixture-other")
        XCTAssertTrue(other.label.contains("Other app"))

        tap(revealInSettings("settings.appSession.revoke.sess-fixture-other"))
        let alert = app.alerts.firstMatch
        XCTAssertTrue(alert.waitForExistence(timeout: 10))
        XCTAssertTrue(alert.label.contains("Sign out this app sign-in?"))
        alert.buttons
            .matching(NSPredicate(format: "label == %@", "Sign out"))
            .firstMatch
            .tap()

        let state = revealInSettings("settings.appSessionState.sess-fixture-other")
        XCTAssertTrue(state.label.contains("Revoked"))
        // The current app sign-in survives an isolated revocation.
        XCTAssertTrue(
            revealInSettings("settings.appSessionState.sess-fixture-ios")
                .label
                .contains("Active")
        )
    }

    func testRevokeAllShowsPendingAndSignsOutLocally() {
        openSettings()
        tap(revealInSettings("settings.appSession.revokeAll"))

        let alert = app.alerts.firstMatch
        XCTAssertTrue(alert.waitForExistence(timeout: 10))
        XCTAssertTrue(alert.label.contains("Sign out all app sign-ins?"))
        alert.buttons
            .matching(NSPredicate(format: "label == %@", "Sign out all apps"))
            .firstMatch
            .tap()

        // The local app sign-in ends and Core's pending remote sign-out is
        // presented as typed state rather than a confirmed sign-out.
        let pending = element("settings.status.pendingSignOut")
        for _ in 0..<10 where !pending.exists {
            app.swipeDown()
        }
        XCTAssertTrue(pending.waitForExistence(timeout: 15))
    }

    func testDefaultComputerSelectionShowsCurrent() {
        openSettings()
        let row = revealInSettings("settings.defaultHost.travel-laptop")
        tap(row)
        XCTAssertTrue(
            waitFor("settings.defaultHost.current.travel-laptop").waitForExistence(timeout: 10)
        )
    }

    func testDiagnosticsAvailableFromProductionSettingsWithoutPrivateMarkers() {
        openSettings()
        tap(revealInSettings("settings.diagnostics.open"))

        // The full report is collapsed by default; expanding it must not
        // reveal private markers.
        tap(waitFor("diagnostics.fullReport"))
        let preview = waitFor("diagnostics.preview")
        XCTAssertTrue(preview.label.contains("\"schema\": \"whalerein/v1\""))
        XCTAssertTrue(preview.label.contains("\"hosts\""))
        XCTAssertFalse(preview.label.contains("inv_SENSITIVE_VALUE"))
        XCTAssertFalse(preview.label.contains("PRIVATE_KEY_MATERIAL"))

        // Sharing opens the system activity sheet directly; cancelling it
        // leaves the capture shareable and never surfaces private markers.
        tap(waitFor("diagnostics.share"))
        let activity = app.otherElements["ActivityListView"]
        XCTAssertTrue(activity.waitForExistence(timeout: 10))
        if app.buttons["Close"].waitForExistence(timeout: 2) {
            app.buttons["Close"].tap()
        } else {
            app.swipeDown()
        }
        XCTAssertTrue(waitFor("diagnostics.share").waitForExistence(timeout: 10))
    }

    func testRevokeAndForgetHaveDistinctConfirmations() {
        openSettings()
        tap(revealInSettings("settings.revoke"))

        let alert = app.alerts.firstMatch
        XCTAssertTrue(alert.waitForExistence(timeout: 10))
        XCTAssertTrue(alert.label.contains("Revoke this device"))
        alert.buttons
            .matching(NSPredicate(format: "label == %@", "Cancel"))
            .firstMatch
            .tap()

        // Cancel leaves the paired conversation in place.
        XCTAssertTrue(waitFor("conversation.settings").exists)

        tap(revealInSettings("settings.forget"))
        let forgetAlert = app.alerts.firstMatch
        XCTAssertTrue(forgetAlert.waitForExistence(timeout: 10))
        XCTAssertTrue(forgetAlert.label.contains("Forget this device"))
        XCTAssertFalse(forgetAlert.label.contains("Revoke this device"))
        forgetAlert.buttons
            .matching(NSPredicate(format: "label == %@", "Cancel"))
            .firstMatch
            .tap()
        XCTAssertTrue(waitFor("conversation.settings").exists)
    }
}
