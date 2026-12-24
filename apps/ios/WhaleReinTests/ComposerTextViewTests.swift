// Regression tests for ComposerUITextView native insets, edge hit-testing,
// placeholder visibility, and 1...6 line dynamic height clamping.

import SwiftUI
import UIKit
import XCTest

@testable import WhaleRein

@MainActor
final class ComposerTextViewTests: XCTestCase {
    func testEdgePointsInsideInsetsHitTestToTextView() {
        let textView = ComposerUITextView(textInsets: ComposerTextView.defaultInsets)
        textView.placeholder = "Message"
        let layout = textView.measuredLayout(
            forWidth: 300,
            minHeight: ComposerTextView.defaultMinHeight,
            maxLines: ComposerTextView.defaultMaxLines
        )
        textView.frame = CGRect(x: 0, y: 0, width: 300, height: layout.height)
        textView.layoutIfNeeded()

        XCTAssertEqual(layout.height, ComposerTextView.defaultMinHeight)
        XCTAssertFalse(layout.shouldScroll)

        let edgePoints: [(String, CGPoint)] = [
            ("leading inset", CGPoint(x: 2, y: layout.height / 2)),
            ("top inset", CGPoint(x: 60, y: 2)),
            ("bottom inset", CGPoint(x: 60, y: layout.height - 2)),
            ("top-left corner inside insets", CGPoint(x: 4, y: 4)),
            ("bottom-left corner inside insets", CGPoint(x: 4, y: layout.height - 4)),
            ("center", CGPoint(x: 150, y: layout.height / 2)),
        ]

        for (label, point) in edgePoints {
            let hit = textView.hitTest(point, with: nil)
            XCTAssertTrue(
                hit?.isDescendant(of: textView) == true,
                "Expected \(label) at \(point) to hit ComposerUITextView hierarchy, got \(String(describing: hit))"
            )
        }
    }

    func testMultilineLayoutGrowsAndClampsAtMaxLinesWithScrolling() {
        let textView = ComposerUITextView(textInsets: ComposerTextView.defaultInsets)
        let width: CGFloat = 280

        textView.text = ""
        let singleLine = textView.measuredLayout(
            forWidth: width,
            minHeight: ComposerTextView.defaultMinHeight,
            maxLines: ComposerTextView.defaultMaxLines
        )
        XCTAssertEqual(singleLine.height, ComposerTextView.defaultMinHeight)
        XCTAssertFalse(singleLine.shouldScroll)

        textView.text = (1...3).map { "Line \($0)" }.joined(separator: "\n")
        let threeLines = textView.measuredLayout(
            forWidth: width,
            minHeight: ComposerTextView.defaultMinHeight,
            maxLines: ComposerTextView.defaultMaxLines
        )
        XCTAssertGreaterThan(threeLines.height, singleLine.height)
        XCTAssertFalse(threeLines.shouldScroll)

        textView.text = (1...12).map { "Line \($0)" }.joined(separator: "\n")
        let overflowLines = textView.measuredLayout(
            forWidth: width,
            minHeight: ComposerTextView.defaultMinHeight,
            maxLines: ComposerTextView.defaultMaxLines
        )
        XCTAssertGreaterThan(overflowLines.height, threeLines.height)
        XCTAssertTrue(overflowLines.shouldScroll)

        textView.applyScrollBehavior(shouldScroll: overflowLines.shouldScroll)
        XCTAssertTrue(textView.isScrollEnabled)

        textView.text = ""
        let collapsed = textView.measuredLayout(
            forWidth: width,
            minHeight: ComposerTextView.defaultMinHeight,
            maxLines: ComposerTextView.defaultMaxLines
        )
        textView.applyScrollBehavior(shouldScroll: collapsed.shouldScroll)
        XCTAssertEqual(collapsed.height, ComposerTextView.defaultMinHeight)
        XCTAssertFalse(textView.isScrollEnabled)
        XCTAssertEqual(textView.contentOffset, .zero)
    }

    func testPlaceholderAndAccessibilityHintTrackTextPresence() {
        let textView = ComposerUITextView(textInsets: ComposerTextView.defaultInsets)
        textView.placeholder = "Ask anything"
        XCTAssertEqual(textView.accessibilityHint, "Ask anything")

        textView.text = "Hello"
        XCTAssertNil(textView.accessibilityHint)

        textView.text = ""
        XCTAssertEqual(textView.accessibilityHint, "Ask anything")
    }

    func testCoordinatorPropagatesEditingAndTextChanges() {
        var text = ""
        var focused = false
        let representable = ComposerTextView(
            text: Binding(get: { text }, set: { text = $0 }),
            placeholder: "Message",
            isFocused: Binding(get: { focused }, set: { focused = $0 })
        )
        let coordinator = representable.makeCoordinator()
        let textView = ComposerUITextView(textInsets: ComposerTextView.defaultInsets)
        coordinator.textView = textView

        textView.text = "Draft update"
        coordinator.textViewDidChange(textView)
        XCTAssertEqual(text, "Draft update")

        let beginExpectation = expectation(description: "focus becomes true")
        coordinator.textViewDidBeginEditing(textView)
        DispatchQueue.main.async {
            XCTAssertTrue(focused)
            beginExpectation.fulfill()
        }
        wait(for: [beginExpectation], timeout: 1.0)

        let endExpectation = expectation(description: "focus becomes false")
        coordinator.textViewDidEndEditing(textView)
        DispatchQueue.main.async {
            XCTAssertFalse(focused)
            endExpectation.fulfill()
        }
        wait(for: [endExpectation], timeout: 1.0)
    }
}
