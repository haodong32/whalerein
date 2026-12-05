import XCTest

final class ConversationViewportUITests: WhaleReinUITestCase {
    func testTranscriptScrollsBehindComposerAndLatestRemainsReachable() {
        launchAndOpenConversation(scenario: "conversation.baseline")
        let scroll = waitFor("conversation.scroll")
        let composer = waitFor("composer.model")
        let field = waitFor("composer.field")
        if #available(iOS 26.0, *) {
            XCTAssertGreaterThan(scroll.frame.maxY, composer.frame.minY)
        }
        let approval = waitFor("approval.allowOnce")
        XCTAssertTrue(approval.isHittable)
        XCTAssertLessThanOrEqual(approval.frame.maxY, composer.frame.minY + 1)
        scroll.swipeDown()
        capture("conversation-scroll-edge")
        tap(field)
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 10))
        field.typeText("First line\nSecond line\nThird line\nFourth line")
        let jump = element("conversation.jumpToLatest")
        if jump.waitForExistence(timeout: 3) { tap(jump) }
        for _ in 0..<6 {
            if approval.isHittable, approval.frame.maxY <= composer.frame.minY + 1 { break }
            scroll.swipeUp()
        }
        XCTAssertTrue(approval.isHittable)
        XCTAssertLessThanOrEqual(approval.frame.maxY, composer.frame.minY + 1)
    }
    private let scenario = "conversation.delayed-viewport"

    func testSendAcrossFirstPageBoundaryKeepsReadingPosition() throws {
        launchAndOpenConversation(scenario: scenario)
        _ = waitFor("message.msg-0320")
        scrollConversationUp(times: 1)
        try sendWhileReading("Viewport fixture send", evidencePrefix: "first-page-send")
    }

    func testAutomaticPrependPreservesVisibleRow() throws {
        launchAndOpenConversation(scenario: scenario)
        _ = waitFor("message.msg-0320")
        let loading = element("history.loadingEarlier")
        // Resolve the scroll view once: its accessibility element is briefly
        // rebuilt during paging, so re-waiting on every swipe is both slow and
        // prone to exhausting the case budget.
        let scroll = waitFor("conversation.scroll")
        for _ in 0..<15 where !loading.exists {
            scroll.swipeDown()
        }
        XCTAssertTrue(loading.waitForExistence(timeout: 5))
        let anchor = try visibleAnchor()
        capture("prepend-in-flight")
        // Accessibility can briefly omit the loading indicator and the
        // transcript rows while rendering a new snapshot.
        // The paging header changes height while older history loads; the row
        // must stay within one small layout adjustment, not jump rows.
        waitForRetainedAnchor(anchor, after: loading, accuracy: 32)
        capture("prepend-settled")
        scrollConversationUp(times: 1)
        let older = try visibleAnchor()
        XCTAssertLessThan(older.identifier, "message.msg-0271")
        try sendWhileReading("Long transcript send", evidencePrefix: "long-transcript-send")
    }

    func testAnswerAndAuthoritativeRemovalKeepCommittedRowsVisible() throws {
        // The slow-removal scenario keeps the answered batch observable, so the
        // reading position can be measured while the submitted card is still
        // present and again after the Host removes it.
        launchAndOpenConversation(scenario: "questions.pending.slow-removal")
        tap(revealByScrolling("question.option.question-channel.0"))
        tap(revealByScrolling("question.review.question-release-s-001"))
        let submit = waitFor("question.submit.question-release-s-001")
        XCTAssertTrue(submit.isEnabled)
        tap(submit)

        // The reviewed card locks read-only instead of falling back to an
        // editable blank state.
        let submitted = waitFor("question.submitted.question-release-s-001", timeout: 10)
        XCTAssertTrue(submitted.exists)
        XCTAssertFalse(element("question.submit.question-release-s-001").exists)

        // Read rows above the read-only card; it must stay in place.
        waitFor("conversation.scroll").swipeDown()
        let anchor = try visibleAnchor()
        capture("answer-reading-above")

        XCTAssertTrue(waitForDisappearance("question.card.question-release-s-001", timeout: 20))
        assertRetained(anchor)
        capture("answer-settled")
    }

    private func sendWhileReading(_ text: String, evidencePrefix: String) throws {
        let anchor = try visibleAnchor()
        capture("\(evidencePrefix)-before-keyboard")
        let field = waitFor("composer.field")
        tap(field)
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 5))
        assertRetained(anchor)
        field.typeText(text)
        assertRetained(anchor)
        capture("\(evidencePrefix)-before-receipt")
        tap(waitFor("composer.send"))
        assertRetained(anchor)
        capture("\(evidencePrefix)-pending")

        // The committed echo can be below the realised accessibility subtree.
        assertRetained(anchor, settledFor: 5)
        capture("\(evidencePrefix)-settled")
        let jump = "conversation.jumpToLatest"
        tap(waitFor(jump))
        let echo = waitFor("message.msg-echo-cmd-0001")
        let viewport = waitFor("conversation.scroll")
        XCTAssertGreaterThan(echo.frame.intersection(viewport.frame).height, 8)
        // The first jump can coincide with the keyboard or transcript settling.
        // Re-query the affordance before tapping it again on a settled layout.
        if !waitForDisappearance(jump, timeout: 3) {
            tap(waitFor(jump))
        }
        XCTAssertTrue(waitForDisappearance(jump))
    }

    private struct ReadingAnchor {
        let identifier: String
        let offset: CGFloat
    }

    private func visibleAnchor() throws -> ReadingAnchor {
        let viewport = waitFor("conversation.scroll").frame
        let readableRegion = CGRect(
            x: viewport.minX, y: viewport.minY + 64,
            width: viewport.width, height: viewport.height * 0.45 - 64
        )
        // One accessibility snapshot replaces a per-element enumeration. A
        // long transcript has hundreds of descendants, and each element query
        // is an IPC round trip that can add minutes to the case.
        var candidates: [ReadingAnchor] = []
        func collect(_ element: XCUIElementSnapshot) {
            if element.identifier.hasPrefix("message.") {
                let frame = element.frame
                if frame.intersection(readableRegion).height > 8 {
                    candidates.append(
                        ReadingAnchor(
                            identifier: element.identifier,
                            offset: frame.minY - viewport.minY
                        )
                    )
                }
            }
            for child in element.children {
                collect(child)
            }
        }
        collect(try app.snapshot())
        return try XCTUnwrap(candidates.min { $0.offset < $1.offset })
    }

    private func waitForRetainedAnchor(
        _ anchor: ReadingAnchor,
        after loading: XCUIElement,
        accuracy: CGFloat = 1,
        file: StaticString = #filePath,
        line: UInt = #line
    ) {
        let viewport = element("conversation.scroll")
        let row = element(anchor.identifier)
        let deadline = Date().addingTimeInterval(25)
        var settledSamples = 0
        repeat {
            var settled = false
            if !loading.exists, row.exists, viewport.exists {
                let frame = row.frame
                let viewportFrame = viewport.frame
                settled = frame.intersection(viewportFrame).height > 8
                    && abs(frame.minY - viewportFrame.minY - anchor.offset) <= accuracy
            }
            settledSamples = settled ? settledSamples + 1 : 0
            if settledSamples == 2 { return }
            RunLoop.current.run(until: Date().addingTimeInterval(0.2))
        } while Date() < deadline
        capture("prepend-did-not-settle")
        XCTAssertFalse(loading.exists, "Older history did not finish loading", file: file, line: line)
        assertRetained(anchor, accuracy: accuracy, file: file, line: line)
    }

    /// Proves the anchored committed row is still realised and inside the
    /// viewport without pinning its pixel offset across a card layout change.
    private func assertVisible(
        _ anchor: ReadingAnchor,
        file: StaticString = #filePath,
        line: UInt = #line
    ) {
        let viewport = element("conversation.scroll")
        let row = element(anchor.identifier)
        XCTAssertTrue(row.exists, "Expected the reading anchor to stay realised", file: file, line: line)
        XCTAssertGreaterThan(row.frame.intersection(viewport.frame).height, 8, file: file, line: line)
    }

    private func assertRetained(
        _ anchor: ReadingAnchor,
        accuracy: CGFloat = 1,
        settledFor duration: TimeInterval = 0,
        file: StaticString = #filePath,
        line: UInt = #line
    ) {
        let viewport = element("conversation.scroll")
        let row = element(anchor.identifier)
        let deadline = Date().addingTimeInterval(duration)
        repeat {
            XCTAssertTrue(row.exists, "Expected the reading anchor to stay realised", file: file, line: line)
            let frame = row.frame
            XCTAssertGreaterThan(frame.intersection(viewport.frame).height, 8, file: file, line: line)
            XCTAssertEqual(frame.minY - viewport.frame.minY, anchor.offset, accuracy: accuracy, file: file, line: line)
            if Date() < deadline {
                RunLoop.current.run(until: Date().addingTimeInterval(0.15))
            }
        } while Date() < deadline
    }

    private func capture(_ name: String) {
        let attachment = XCTAttachment(screenshot: app.screenshot())
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
    }
}
