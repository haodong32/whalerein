import XCTest

final class ConversationRegressionUITests: WhaleReinUITestCase {
    func testOutgoingBubbleRemainsVisibleThroughReplyWithoutEcho() {
        launchAndOpenConversation(scenario: "conversation.reply-without-echo")
        let field = waitFor("composer.field")
        tap(field)
        let prompt = "Outgoing fixture prompt"
        field.typeText(prompt)
        tap(waitFor("composer.send"))
        XCTAssertTrue(app.staticTexts[prompt].waitForExistence(timeout: 10))

        continueAfterFailure = true
        XCTAssertEqual(countElements(label: prompt), 1, "After acceptance")
        _ = waitFor("conversation.preview")
        XCTAssertEqual(countElements(label: prompt), 1, "While streaming")
        let reply = app.staticTexts["Completed fixture reply"]
        XCTAssertTrue(reply.waitForExistence(timeout: 15))
        XCTAssertEqual(countElements(label: prompt), 1, "After the final reply")
        let outgoing = app.staticTexts[prompt]
        if outgoing.exists, reply.exists {
            XCTAssertLessThan(outgoing.frame.minY, reply.frame.minY)
        }
    }

    func testShortHistoryOffersRetryThenContinueUntilExhausted() {
        launchAndOpenConversation(scenario: "conversation.short-history-retry")
        let original = waitFor("message.short-3")
        let retry = waitFor("history.continueLoading")
        waitFor("history.error")
        let field = waitFor("composer.field")
        let keyboard = app.keyboards.firstMatch
        tap(field)
        if !keyboard.waitForExistence(timeout: 3) {
            tap(waitFor("composer.field"))
        }
        XCTAssertTrue(keyboard.waitForExistence(timeout: 10))
        waitFor("composer.field").typeText("Fixture draft")
        let viewport = waitFor("conversation.scroll")
        XCTAssertTrue(original.exists)
        let initialOffset = original.frame.minY - viewport.frame.minY

        tap(retry)
        _ = waitFor("message.short-2")
        XCTAssertTrue(waitForDisappearance("history.error"))
        XCTAssertTrue(original.exists)
        XCTAssertEqual(original.frame.minY - viewport.frame.minY, initialOffset, accuracy: 1)
        tap(waitFor("history.continueLoading"))
        _ = waitFor("message.short-1")
        XCTAssertTrue(waitForDisappearance("history.continueLoading"))
        XCTAssertTrue(original.exists)
        XCTAssertEqual(original.frame.minY - viewport.frame.minY, initialOffset, accuracy: 1)
        XCTAssertEqual(field.value as? String, "Fixture draft")
    }
}
