// Core navigation and conversation flows: pairing, host/session selection,
// reading while streaming, sending idle/running, tool expansion, copy and jump.

import XCTest

final class NavigationAndConversationUITests: WhaleReinUITestCase {
    func testPendingQueueOnlyAppearsAboveComposerWhenItHasItems() {
        launchAndOpenConversation(scenario: "conversation.baseline")
        XCTAssertFalse(element("queue.surface").exists)
        launchAndOpenConversation(scenario: "queue.pending")
        let queue = waitFor("queue.surface")
        XCTAssertTrue(waitFor("queue.item.queue-1").exists)
        XCTAssertLessThanOrEqual(queue.frame.maxY, waitFor("composer.field").frame.minY)
    }

    func testComposerModelAndReasoningSelection() {
        launchAndOpenConversation(scenario: "conversation.baseline")
        let model = waitFor("composer.model")
        XCTAssertTrue(model.label.contains("Sonnet"))
        tap(model)
        XCTAssertTrue(waitFor("composer.model.anthropic.sonnet").isSelected)
        tap(waitFor("composer.model.anthropic.opus"))
        let low = waitFor("composer.effort.low")
        if !low.isHittable {
            app.swipeUp()
        }
        tap(low)
        let selected = XCTNSPredicateExpectation(predicate: NSPredicate(format: "isSelected == true"), object: low)
        XCTAssertEqual(XCTWaiter.wait(for: [selected], timeout: 10), .completed)
        tap(app.buttons["Done"])
        XCTAssertTrue(waitFor("composer.model").label.contains("Opus"))
        XCTAssertTrue(waitFor("composer.reasoning").label.contains("Low"))
    }

    func testPairingToConversation() {
        launchApp()
        waitForLabel("Pair your iPhone")
        completePairing()

        // The paired app restores a conversation directly; the toolbar switcher
        // is the only Host/session entry point.
        let connection = waitFor("host.connectionStatus")
        XCTAssertEqual(connection.value as? String, "Connected")
        XCTAssertTrue(element("message.msg-0320").waitForExistence(timeout: 10))
        XCTAssertTrue(element("approval.card.\(Self.approvalId)").exists)

        openSwitcher()
        let picker = waitFor("host.picker")
        XCTAssertTrue((picker.value as? String ?? "").contains("Online"))
        XCTAssertTrue((picker.value as? String ?? "").contains("Selected"))
        tap(waitFor("switcher.close"))
        waitFor("composer.field")
    }

    func testSwitcherRetainsSessionsAndOffersCreateInToolbar() {
        launchAndOpenConversation(scenario: "conversation.baseline")
        openSwitcher()
        XCTAssertTrue(waitFor("session.row.s-001").exists)
        XCTAssertFalse(element("switcher.addHost").exists)
        let create = waitFor("sessions.create")
        XCTAssertLessThan(create.frame.minY, waitFor("host.picker").frame.minY)
        tap(waitFor("switcher.close"))

        openSwitcher()
        XCTAssertTrue(waitFor("session.row.s-001").exists)
        XCTAssertFalse(element("sessions.loading").exists)
        tap(waitFor("sessions.create"))
        XCTAssertTrue(waitFor("create.useDefaults").exists)
    }

    func testSendWhileIdleAndWhileRunning() {
        launchAndOpenConversation()

        let field = waitFor("composer.field")
        tap(field)
        field.typeText("UI test message one")
        tap(waitFor("composer.send"))

        XCTAssertTrue(app.staticTexts["UI test message one"].waitForExistence(timeout: 10))
        XCTAssertTrue(waitFor("composer.stop").exists)
        XCTAssertFalse(element("conversation.controls").exists)
        XCTAssertFalse(element("conversation.sendStatus").exists)

        field.tap()
        field.typeText("UI test message two")
        tap(waitFor("composer.send"))
        XCTAssertTrue(app.staticTexts["UI test message two"].waitForExistence(timeout: 10))
    }

    func testCopyCodeBlockShowsConfirmation() {
        launchAndOpenConversation()

        let copy = waitFor("code.copy.msg-0320-1")
        if !copy.isHittable {
            scrollConversationUp(times: 1)
        }
        tap(copy)
        XCTAssertTrue(waitFor("code.copied").exists)
    }

    func testToolResultShowsCollapsedSummary() {
        launchAndOpenConversation(scenario: "conversation.baseline")

        // Expansion is covered by the model's scroll-anchor tests; this flow
        // checks the collapsed row's meaning without depending on hit-testing.
        let expand = revealByScrolling("tool.expand.msg-0319-block-0")
        XCTAssertEqual(expand.value as? String, "Show details")
        XCTAssertFalse(element("tool.details.msg-0319-block-0").exists)
    }

    func testConversationFollowsGrowingReplyWithoutReaderInteraction() {
        launchAndOpenConversation(scenario: "conversation.streaming")
        let viewport = waitFor("conversation.scroll")
        let preview = waitFor("conversation.preview")
        XCTAssertLessThanOrEqual(preview.frame.maxY, viewport.frame.maxY + 1)
        XCTAssertGreaterThan(preview.frame.maxY, viewport.frame.minY)
        XCTAssertFalse(element("conversation.jumpToLatest").exists)

        let committed = waitFor("message.msg-live-0001")
        XCTAssertLessThanOrEqual(committed.frame.maxY, viewport.frame.maxY + 1)
        XCTAssertGreaterThan(committed.frame.maxY, viewport.frame.minY)
    }

    func testReadingOlderRowsWhileStreamingRetainsAnchorAndJumps() {
        // Restoring the conversation starts the scripted stream.
        // Opening the switcher first could let the short stream end.
        launchAndOpenConversation(scenario: "conversation.streaming")
        XCTAssertTrue(waitFor("conversation.preview").exists)

        scrollConversationUp(times: 4)
        guard let anchor = firstVisibleMessageRow() else {
            XCTFail("Expected a visible message row after scrolling up")
            return
        }
        let identifier = anchor.identifier
        let initialFrame = anchor.frame

        Thread.sleep(forTimeInterval: 2.0)

        let restored = element(identifier)
        XCTAssertTrue(restored.exists, "The row being read should remain realised")
        XCTAssertEqual(Double(restored.frame.minY), Double(initialFrame.minY), accuracy: 8, "The reading position should not move while streaming")

        // The jump affordance must appear while output is still streaming.
        XCTAssertTrue(waitFor("conversation.jumpToLatest").exists)

        // Let the scripted stream settle before jumping. Tapping mid-update races
        // the animation on a loaded Simulator; the reading-position assertion
        // above already covers the streaming case.
        XCTAssertTrue(
            waitForDisappearance("conversation.preview", timeout: 40),
            "The scripted stream did not finish"
        )

        let jump = waitFor("conversation.jumpToLatest")
        tap(jump)
        XCTAssertTrue(
            waitForDisappearance("conversation.jumpToLatest", timeout: 15),
            "Jump to latest stayed visible after returning to the end of the transcript"
        )
    }

    func testSwitchingHostsDropsLateEventsFromThePreviousWatch() {
        launchAndOpenConversation(scenario: "conversation.late-event")
        _ = waitFor("approval.card.\(Self.approvalId)")

        openSwitcher()
        chooseHost("travel-laptop")
        let session = waitFor("session.row.s-101")
        tap(session)
        waitFor("composer.field")

        Thread.sleep(forTimeInterval: 2.5)
        assertNoElement(containing: "LATE-EVENT-LEAK")
        XCTAssertTrue(waitFor("message.msg-0014").exists)
    }
}
