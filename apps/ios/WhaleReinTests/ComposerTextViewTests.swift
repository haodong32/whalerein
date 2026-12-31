// Regression tests for ComposerUITextView native insets, edge hit-testing,
// placeholder visibility, and 1...6 line dynamic height clamping.

import SwiftUI
import UIKit
import WhaleReinMobile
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

    // MARK: - Hardware keyboard shortcuts

    func testSubmitShortcutIsIgnoredWhileIMECompositionIsActive() {
        let textView = ComposerUITextView(textInsets: ComposerTextView.defaultInsets)
        var submissions = 0
        textView.onSubmit = { submissions += 1 }

        XCTAssertFalse(textView.handleKeyCommand(.submit, isComposing: true))
        XCTAssertEqual(submissions, 0)

        XCTAssertTrue(textView.handleKeyCommand(.submit, isComposing: false))
        XCTAssertEqual(submissions, 1)
    }

    func testEscapeShortcutDismissesFocusWithoutSubmittingOrStopping() {
        let textView = ComposerUITextView(textInsets: ComposerTextView.defaultInsets)
        var submissions = 0
        var dismissals = 0
        textView.onSubmit = { submissions += 1 }
        // ComposerView wires this to `focused = false`; Escape has no path to
        // the interrupt/stop action, so a running turn is never cancelled.
        textView.onEscape = { dismissals += 1 }

        XCTAssertTrue(textView.handleKeyCommand(.escape, isComposing: false))
        XCTAssertEqual(dismissals, 1)
        XCTAssertEqual(submissions, 0)

        // Composition always wins: the IME keeps Escape while marked text exists.
        XCTAssertFalse(textView.handleKeyCommand(.escape, isComposing: true))
        XCTAssertEqual(dismissals, 1)
    }

    func testShortcutResolutionLeavesPlainReturnToTheTextSystem() {
        XCTAssertEqual(
            ComposerKeyCommand.resolve(input: "\r", modifierFlags: .command),
            .submit
        )
        XCTAssertNil(
            ComposerKeyCommand.resolve(input: "\r", modifierFlags: []),
            "Plain Return must insert a newline, not submit"
        )
        XCTAssertEqual(
            ComposerKeyCommand.resolve(input: UIKeyCommand.inputEscape, modifierFlags: []),
            .escape
        )
        XCTAssertNil(
            ComposerKeyCommand.resolve(input: UIKeyCommand.inputEscape, modifierFlags: .command)
        )
    }

    func testTextViewRegistersSubmitAndEscapeKeyCommands() {
        let textView = ComposerUITextView(textInsets: ComposerTextView.defaultInsets)
        let commands = textView.keyCommands ?? []

        XCTAssertTrue(commands.contains {
            $0.input == "\r" && $0.modifierFlags == .command && $0.wantsPriorityOverSystemBehavior
        })
        XCTAssertTrue(commands.contains {
            $0.input == UIKeyCommand.inputEscape && $0.modifierFlags.isEmpty
        })
    }

    func testImagePasteInterceptionOnlyWhenClipboardHasOnlyAnImage() {
        XCTAssertTrue(
            ComposerUITextView.shouldInterceptImagePaste(
                hasImages: true,
                hasStrings: false,
                hasHandler: true
            )
        )
        XCTAssertFalse(
            ComposerUITextView.shouldInterceptImagePaste(
                hasImages: true,
                hasStrings: true,
                hasHandler: true
            ),
            "a mixed clipboard keeps the standard Paste item"
        )
        XCTAssertFalse(
            ComposerUITextView.shouldInterceptImagePaste(
                hasImages: true,
                hasStrings: false,
                hasHandler: false
            ),
            "without a stage handler the text view must not swallow Paste"
        )
        XCTAssertFalse(
            ComposerUITextView.shouldInterceptImagePaste(
                hasImages: false,
                hasStrings: false,
                hasHandler: true
            )
        )
    }

    func testCoordinatorReportsUTF16CursorAndText() {
        var text = ""
        var focused = false
        var reported: [(String, Int)] = []
        var representable = ComposerTextView(
            text: Binding(get: { text }, set: { text = $0 }),
            placeholder: "Message",
            isFocused: Binding(get: { focused }, set: { focused = $0 })
        )
        representable.onSelectionChange = { reported.append(($0, $1)) }
        let coordinator = representable.makeCoordinator()

        let textView = ComposerUITextView(textInsets: ComposerTextView.defaultInsets)
        coordinator.textView = textView
        textView.text = "héllo @fi"
        textView.selectedRange = NSRange(location: 9, length: 0)

        coordinator.textViewDidChange(textView)
        coordinator.textViewDidChangeSelection(textView)

        XCTAssertEqual(reported.count, 1, "identical text+caret must deduplicate across delegate callbacks")
        XCTAssertEqual(reported.last?.0, "héllo @fi")
        XCTAssertEqual(
            reported.last?.1,
            9,
            "the reported offset must be UTF-16, matching Core's cursor contract"
        )
    }

    func testShortcutActionAvailabilityDefersToActiveIMEComposition() {
        let textView = ComposerUITextView(textInsets: ComposerTextView.defaultInsets)
        let submit = #selector(ComposerUITextView.handleSubmitKeyCommand)
        let escape = #selector(ComposerUITextView.handleEscapeKeyCommand)

        XCTAssertEqual(textView.shortcutActionAvailability(for: submit, isComposing: true), false)
        XCTAssertEqual(textView.shortcutActionAvailability(for: escape, isComposing: true), false)
        XCTAssertEqual(textView.shortcutActionAvailability(for: submit, isComposing: false), true)
        XCTAssertEqual(textView.shortcutActionAvailability(for: escape, isComposing: false), true)
        XCTAssertNil(
            textView.shortcutActionAvailability(for: #selector(UIResponderStandardEditActions.copy(_:)), isComposing: true)
        )
    }

    // MARK: - Inline command/skill highlighting

    func testApplyHighlightedRangesStylesRecognizedPrefixAndPreservesCaret() {
        let textView = ComposerUITextView(textInsets: ComposerTextView.defaultInsets)
        textView.tintColor = .systemBlue
        textView.text = "/review check logs"
        textView.selectedRange = NSRange(location: 12, length: 0)

        textView.applyHighlightedRanges([NSRange(location: 0, length: 7)])

        let attributed = try? XCTUnwrap(textView.attributedText)
        XCTAssertEqual(attributed?.string, "/review check logs")
        let tokenColor = attributed?.attribute(.foregroundColor, at: 1, effectiveRange: nil) as? UIColor
        let bodyColor = attributed?.attribute(.foregroundColor, at: 10, effectiveRange: nil) as? UIColor
        XCTAssertEqual(tokenColor, .systemBlue)
        XCTAssertEqual(bodyColor, .label)
        XCTAssertEqual(textView.selectedRange, NSRange(location: 12, length: 0))
        XCTAssertEqual(textView.typingAttributes[.foregroundColor] as? UIColor, .label)
    }

    func testApplyHighlightedRangesIgnoresOutOfBoundsAndClearsCleanly() {
        let textView = ComposerUITextView(textInsets: ComposerTextView.defaultInsets)
        textView.tintColor = .systemBlue
        textView.text = "/review"

        textView.applyHighlightedRanges([
            NSRange(location: 0, length: 7),
            NSRange(location: 10, length: 5),
            NSRange(location: -1, length: 3)
        ])
        let highlighted = textView.attributedText.attribute(.foregroundColor, at: 0, effectiveRange: nil) as? UIColor
        XCTAssertEqual(highlighted, .systemBlue)

        textView.applyHighlightedRanges([])
        let cleared = textView.attributedText.attribute(.foregroundColor, at: 0, effectiveRange: nil) as? UIColor
        XCTAssertEqual(cleared, .label)

        textView.text = ""
        textView.applyHighlightedRanges([NSRange(location: 0, length: 7)])
        XCTAssertEqual(textView.typingAttributes[.foregroundColor] as? UIColor, .label)
    }

    func testApplyHighlightedRangesShortCircuitsWhenEmptyWithoutRewritingAttributedText() {
        let textView = ComposerUITextView(textInsets: ComposerTextView.defaultInsets)
        let customKey = NSAttributedString.Key("WhaleReinTestMarker")
        textView.attributedText = NSAttributedString(string: "Hello", attributes: [customKey: "kept"])

        // When both old and new ranges are empty, attributedText must not be rewritten.
        textView.applyHighlightedRanges([])
        XCTAssertEqual(textView.attributedText.attribute(customKey, at: 0, effectiveRange: nil) as? String, "kept")

        // Applying a non-empty highlight rewrites attributedText, and clearing
        // back to empty resets attributes once.
        textView.applyHighlightedRanges([NSRange(location: 0, length: 5)])
        XCTAssertNil(textView.attributedText.attribute(customKey, at: 0, effectiveRange: nil))
        textView.applyHighlightedRanges([])
        let cleared = textView.attributedText.attribute(.foregroundColor, at: 0, effectiveRange: nil) as? UIColor
        XCTAssertEqual(cleared, .label)
    }

    func testConversationAvailabilityPresentationCoversAllCases() {
        let live = ConversationAvailabilityPresentation.project(
            availability: .live, agentName: "DSH", error: nil
        )
        XCTAssertFalse(live.isConfirmedOffline)
        XCTAssertFalse(live.isTerminalUnavailable)
        XCTAssertTrue(live.isHostOnlineForPicker)

        let reconnecting = ConversationAvailabilityPresentation.project(
            availability: .reconnecting, agentName: "DSH", error: nil
        )
        XCTAssertFalse(reconnecting.isConfirmedOffline)
        XCTAssertFalse(reconnecting.isTerminalUnavailable)
        XCTAssertFalse(reconnecting.isHostOnlineForPicker)

        let deleted = ConversationAvailabilityPresentation.project(
            availability: .sessionDeleted, agentName: "DSH", error: nil
        )
        XCTAssertTrue(deleted.isConfirmedOffline)
        XCTAssertTrue(deleted.isTerminalUnavailable)
        XCTAssertFalse(deleted.isHostOnlineForPicker)

        let agentOffline = ConversationAvailabilityPresentation.project(
            availability: .agentOffline, agentName: "DSH", error: nil
        )
        XCTAssertTrue(agentOffline.isConfirmedOffline)
        XCTAssertFalse(agentOffline.isTerminalUnavailable)
        XCTAssertTrue(agentOffline.offlineLabel.contains("DSH"))

        XCTAssertEqual(ConversationAvailabilityPresentation.errorSymbol(for: .hostOffline), "wifi.slash")
        XCTAssertEqual(ConversationAvailabilityPresentation.errorSymbol(for: .unauthorized), "lock.slash")
        XCTAssertEqual(ConversationAvailabilityPresentation.errorSymbol(for: .notFound), "doc.questionmark")
        XCTAssertEqual(ConversationAvailabilityPresentation.errorSymbol(for: .internal), "exclamationmark.triangle")
    }
}
