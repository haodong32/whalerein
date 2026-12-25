// Code-block wrap defaults: a block's initial mode comes from the injected
// configuration, and its local toggle never writes back to that configuration.

import SwiftUI
import XCTest
import WhaleReinMobile

@testable import WhaleRein

final class StreamMarkdownCodeBlockTests: XCTestCase {
    func testWrapStateFollowsConfigurationDefault() {
        var configuration = StreamMarkdownConfiguration()
        XCTAssertFalse(StreamMarkdownCodeWrap(configuration: configuration).isWrapped)

        configuration.defaultWrapCodeLines = true
        XCTAssertTrue(StreamMarkdownCodeWrap(configuration: configuration).isWrapped)
    }

    func testLocalToggleNeverMutatesConfiguration() {
        var configuration = StreamMarkdownConfiguration()
        configuration.defaultWrapCodeLines = true
        var wrap = StreamMarkdownCodeWrap(configuration: configuration)

        wrap.toggle()
        XCTAssertFalse(wrap.isWrapped)
        XCTAssertTrue(
            configuration.defaultWrapCodeLines,
            "A per-block toggle must not change the shared default other blocks read"
        )

        wrap.toggle()
        XCTAssertTrue(wrap.isWrapped)
        XCTAssertTrue(configuration.defaultWrapCodeLines)
    }

    func testSyncDefaultUpdatesMountedBlockWhenHostPreferenceChanges() {
        var configuration = StreamMarkdownConfiguration()
        configuration.defaultWrapCodeLines = false
        var wrap = StreamMarkdownCodeWrap(configuration: configuration)
        XCTAssertFalse(wrap.isWrapped)

        wrap.syncDefault(true)
        XCTAssertTrue(wrap.isWrapped)

        wrap.syncDefault(false)
        XCTAssertFalse(wrap.isWrapped)
    }

    func testMarkdownViewThreadsExplicitDefaultIntoConfiguration() {
        var view = MarkdownView(text: "```\ncode\n```", messageId: "message-1")
        XCTAssertFalse(view.configuration.defaultWrapCodeLines)

        view.defaultWrapCodeLines = true
        XCTAssertTrue(view.configuration.defaultWrapCodeLines)
    }
}
