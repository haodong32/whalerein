// Lifecycle, recovery, revocation and approval-refresh journeys against the
// deterministic fixture app. No external stack is required.

import XCTest

final class LifecycleAndRecoveryUITests: WhaleReinUITestCase {
    /// Pairing that lands on the revoked blocking state instead of a composer,
    /// so the helper must not wait for `composer.field`.
    private func pairWithoutWaitingForConversation() {
        let field = waitFor("invitation.field")
        tap(field)
        field.typeText(Self.invitationLink + "\n")
        tap(waitFor("pairing.confirm"))
    }

    private func typeAndSend(_ text: String) {
        let field = waitFor("composer.field")
        tap(field)
        field.typeText(text)
        tap(waitFor("composer.send"))
    }

    func testBackgroundResumeKeepsDraftAndRefreshesConversation() {
        launchAndOpenConversation()
        let field = waitFor("composer.field")
        tap(field)
        field.typeText("resume draft")

        XCUIDevice.shared.press(.home)
        Thread.sleep(forTimeInterval: 1.5)
        app.activate()

        let restored = waitFor("composer.field", timeout: 20)
        XCTAssertEqual(restored.value as? String, "resume draft")
        // The shield drops once the resumed app has unlocked its state; give
        // that asynchronous resume a bounded window instead of sampling once.
        XCTAssertTrue(
            waitForDisappearance("privacy.shield", timeout: 10),
            "the privacy shield stayed up after a successful resume"
        )
        XCTAssertTrue(waitFor("message.msg-0320").waitForExistence(timeout: 20))
    }

    func testRemoteRevocationBlocksConversationAndPairsAgain() {
        launchScenario("onboarding.revoked-on-open")
        pairWithoutWaitingForConversation()

        XCTAssertTrue(waitFor("revoked.title", timeout: 20).waitForExistence(timeout: 20))
        XCTAssertFalse(element("composer.field").exists)

        tap(waitFor("revoked.pair"))
        XCTAssertTrue(waitFor("invitation.field", timeout: 15).exists)
        XCTAssertFalse(element("revoked.title").exists)
    }

    func testRemoteRevocationForgetReturnsToOnboarding() {
        launchScenario("onboarding.revoked-on-open")
        pairWithoutWaitingForConversation()
        _ = waitFor("revoked.title", timeout: 20)

        tap(waitFor("revoked.forget"))
        XCTAssertTrue(waitFor("invitation.field", timeout: 15).exists)
        XCTAssertFalse(element("revoked.title").exists)
    }

    func testWatchEndedDisablesSendAndReconnects() {
        launchAndOpenConversation(scenario: "conversation.watch-ended")
        _ = waitFor("conversation.watchEnded")

        let field = waitFor("composer.field")
        tap(field)
        field.typeText("blocked while ended")
        let send = waitFor("composer.send")
        XCTAssertFalse(send.isEnabled, "Send must be disabled while the watch has ended")

        tap(waitFor("composer.reconnect"))
        XCTAssertTrue(waitForDisappearance("conversation.watchEnded", timeout: 15))
        XCTAssertTrue(waitForEnabled("composer.send", timeout: 15).isEnabled)
    }

    func testUncertainSendJourneyShowsUncertainThenSettles() {
        launchAndOpenConversation(scenario: "conversation.send-uncertain")

        typeAndSend("uncertain journey")
        let status = app.staticTexts["Delivery unconfirmed"]
        XCTAssertTrue(status.waitForExistence(timeout: 10))
        XCTAssertTrue(status.waitForNonExistence(timeout: 15))
        XCTAssertTrue(app.staticTexts["uncertain journey"].waitForExistence(timeout: 10))
    }

    func testRejectedSendStaysInTranscriptWithFailureStatus() {
        launchAndOpenConversation(scenario: "conversation.send-rejected")
        let prompt = "Rejected fixture prompt"
        typeAndSend(prompt)
        XCTAssertTrue(app.staticTexts[prompt].waitForExistence(timeout: 10))
        XCTAssertTrue(app.staticTexts["Failed to send"].waitForExistence(timeout: 10))
        XCTAssertFalse(element("conversation.sendStatus").exists)
        tap(waitForEnabled("composer.send"))
        XCTAssertTrue(app.staticTexts["Failed to send"].waitForExistence(timeout: 10))
        XCTAssertEqual(countElements(label: prompt), 1)
    }

    func testEchoedSendDoesNotDuplicateTheBubble() {
        launchAndOpenConversation(scenario: "conversation.send-echo")

        typeAndSend("single bubble")
        XCTAssertTrue(app.staticTexts["single bubble"].waitForExistence(timeout: 10))
        Thread.sleep(forTimeInterval: 1.5)

        XCTAssertEqual(
            countElements(label: "single bubble"),
            1,
            "A Core echo must replace the optimistic bubble instead of adding a duplicate"
        )
    }

    func testOfflineApprovalDisablesDecisionWithReason() {
        launchAndOpenConversation(scenario: "conversation.offline")
        _ = waitFor("approval.card.\(Self.approvalId)")

        let reason = waitFor("approval.disabledReason.\(Self.approvalId)")
        XCTAssertEqual(reason.label, "Reconnect to decide")
        XCTAssertFalse(waitFor("approval.allowOnce").isEnabled)
        XCTAssertFalse(waitFor("approval.reject").isEnabled)
    }

    func testShortLivedApprovalExpiresOnTheTimer() {
        launchAndOpenConversation(scenario: "approvals.short-lived")
        _ = waitFor("approval.card.\(Self.approvalId)")

        let state = element("approval.state.\(Self.approvalId)")
        let expired = XCTNSPredicateExpectation(
            predicate: NSPredicate(format: "value == %@", "This request expired. Review the latest request."),
            object: state
        )
        XCTAssertEqual(
            XCTWaiter().wait(for: [expired], timeout: 12),
            .completed,
            "The approval timer must advance expiry without a manual redraw"
        )
        XCTAssertFalse(app.buttons["approval.allowOnce"].exists)
    }

    func testFastClockApprovalStaysActionable() {
        launchAndOpenConversation(scenario: "approvals.fast-clock")
        _ = waitFor("approval.card.\(Self.approvalId)")

        let allow = waitForEnabled("approval.allowOnce", timeout: 15)
        XCTAssertEqual(
            element("approval.state.\(Self.approvalId)").value as? String,
            "Waiting for your decision"
        )
        tap(allow)

        let allowed = XCTNSPredicateExpectation(
            predicate: NSPredicate(format: "value == %@", "Allowed once"),
            object: element("approval.state.\(Self.approvalId)")
        )
        XCTAssertEqual(XCTWaiter().wait(for: [allowed], timeout: 10), .completed)
    }

    func testUnavailableApprovalShowsSessionUnavailable() {
        launchAndOpenConversation(scenario: "approvals.unavailable")
        revealByScrolling("approval.card.\(Self.approvalId)")

        XCTAssertEqual(
            element("approval.state.\(Self.approvalId)").value as? String,
            "Session unavailable"
        )
        XCTAssertTrue(waitFor("approval.unavailable.\(Self.approvalId)").exists)
        XCTAssertFalse(app.buttons["approval.allowOnce"].exists)
        XCTAssertFalse(app.buttons["approval.reject"].exists)
    }

    func testDecidedApprovalSurvivesAPendingOnlyCoreRefresh() {
        launchAndOpenConversation(scenario: "approvals.refresh-after-decision")
        _ = waitFor("approval.card.\(Self.approvalId)")

        tap(waitFor("approval.allowOnce"))
        let allowed = XCTNSPredicateExpectation(
            predicate: NSPredicate(format: "value == %@", "Allowed once"),
            object: element("approval.state.\(Self.approvalId)")
        )
        XCTAssertEqual(XCTWaiter().wait(for: [allowed], timeout: 10), .completed)

        Thread.sleep(forTimeInterval: 1.2)
        XCTAssertTrue(element("approval.card.\(Self.approvalId)").exists)
        XCTAssertEqual(
            element("approval.state.\(Self.approvalId)").value as? String,
            "Allowed once"
        )
    }

    func testIncompatibleProtocolShowsUpgradeGuidance() {
        launchScenario("onboarding.incompatible-protocol")
        let field = waitFor("invitation.field")
        tap(field)
        field.typeText(Self.invitationLink + "\n")
        tap(waitFor("pairing.confirm"))

        let guidance = waitFor("conversation.incompatible", timeout: 20)
        XCTAssertTrue(guidance.label.contains("protocol version 2"))
        XCTAssertTrue(guidance.label.contains("supports version 1"))
        XCTAssertFalse(element("composer.field").exists)
    }

    func testLegacyHostWithoutProtocolVersionShowsUpgradeGuidance() {
        launchScenario("onboarding.legacy-protocol")
        let field = waitFor("invitation.field")
        tap(field)
        field.typeText(Self.invitationLink + "\n")
        tap(waitFor("pairing.confirm"))

        let guidance = waitFor("conversation.incompatible", timeout: 20)
        XCTAssertTrue(guidance.label.contains("older peer"), "Got: \(guidance.label)")
        XCTAssertTrue(waitFor("conversation.incompatibleGuidance").exists)
        XCTAssertFalse(element("composer.field").exists)
    }

    func testAddHostEntryPointFromSettings() {
        launchAndOpenConversation()
        tap(waitFor("conversation.settings"))
        tap(scrollTo("settings.addHost"))

        XCTAssertTrue(waitFor("invitation.field", timeout: 20).exists)
        XCTAssertTrue(waitFor("invitation.close").exists)
        tap(waitFor("invitation.close"))
        XCTAssertTrue(waitFor("composer.field", timeout: 15).exists)
    }

    func testRevokeCancelKeepsDevicePaired() {
        launchAndOpenConversation()
        tap(waitFor("conversation.settings"))
        // Settings is a lazy Form that now spans more than one screen. Blind
        // swipes overshoot the destructive section and SwiftUI releases the
        // offscreen rows, so scroll only until the control is hittable.
        tap(scrollTo("settings.revoke"))

        let alert = app.alerts.firstMatch
        XCTAssertTrue(alert.waitForExistence(timeout: 10))
        alert.buttons
            .matching(NSPredicate(format: "label == %@", "Cancel"))
            .firstMatch
            .tap()

        XCTAssertTrue(waitFor("settings.revoke").exists)
        XCTAssertFalse(element("invitation.field").exists)
        tap(waitFor("settings.done"))
        XCTAssertTrue(waitFor("composer.field").exists)
    }

    func testRevokeConfirmReturnsToInvitation() {
        launchAndOpenConversation()
        tap(waitFor("conversation.settings"))
        // Settings is a lazy Form that now spans more than one screen. Blind
        // swipes overshoot the destructive section and SwiftUI releases the
        // offscreen rows, so scroll only until the control is hittable.
        tap(scrollTo("settings.revoke"))

        let alert = app.alerts.firstMatch
        XCTAssertTrue(alert.waitForExistence(timeout: 10))
        let confirm = alert.buttons
            .matching(NSPredicate(format: "label == %@", "Revoke this device"))
            .firstMatch
        XCTAssertTrue(confirm.waitForExistence(timeout: 5))
        confirm.tap()

        XCTAssertTrue(waitFor("invitation.field", timeout: 20).exists)
        XCTAssertFalse(element("composer.field").exists)
    }

    func testDiagnosticsFailureShowsRetryBranch() {
        launchAndOpenConversation(scenario: "conversation.diagnostics-failure")
        tap(waitFor("conversation.settings"))
        tap(scrollTo("settings.diagnostics.open"))

        XCTAssertTrue(waitFor("diagnostics.error", timeout: 15).exists)
        XCTAssertTrue(waitFor("diagnostics.retry").exists)
        tap(waitFor("diagnostics.retry"))
        XCTAssertTrue(waitFor("diagnostics.error", timeout: 15).exists)
    }

    func testLockedKeychainShowsRecoverableGuidance() {
        launchScenario("onboarding.keychain-locked")

        XCTAssertTrue(waitFor("keychain.locked.title", timeout: 20).exists)
        XCTAssertTrue(waitFor("keychain.locked.error").exists)
        XCTAssertFalse(element("invitation.field").exists, "The pairing must be preserved")

        tap(waitFor("keychain.retry"))
        XCTAssertTrue(waitFor("keychain.locked.title", timeout: 20).exists)
        XCTAssertFalse(element("composer.field").exists)
    }

    func testChineseInvalidInvitationErrorIsLocalized() {
        launchApp(["-AppleLanguages", "(zh-Hans)", "-AppleLocale", "zh_Hans"])
        let field = waitFor("invitation.field")
        tap(field)
        field.typeText("not a whalerein link")
        tap(waitFor("invitation.continue"))

        XCTAssertEqual(waitFor("invitation.error").label, "此邀请链接无效。")
    }
}
