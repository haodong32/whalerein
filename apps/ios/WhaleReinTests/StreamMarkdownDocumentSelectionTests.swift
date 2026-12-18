// Document selection for the `text:` entry point: cached/synchronous committed
// documents outrank stale asynchronous parses, empty input clears the previous
// message, streaming keeps the previous prefix parse across the throttle and
// across the stream-end transition, and a cache hit needs no state write.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("StreamMarkdown document selection")
struct StreamMarkdownDocumentSelectionTests {
    private func document(_ tag: UInt64) -> MarkdownDocument {
        MarkdownDocument(
            blocks: [
                MarkdownBlock(
                    stableId: tag,
                    kind: .paragraph(inlines: [
                        MarkdownInlineSpan(
                            kind: .text(value: "document-\(tag)"),
                            style: MarkdownInlineStyle(bold: false, italic: false, strikethrough: false),
                            link: nil
                        ),
                    ])
                ),
            ],
            rootIds: [0]
        )
    }

    private func parsed(
        _ text: String,
        _ document: MarkdownDocument,
        streaming: Bool = false
    ) -> StreamMarkdownParsedDocument {
        StreamMarkdownParsedDocument(
            request: StreamMarkdownParseRequest(text: text, isStreaming: streaming),
            document: document
        )
    }

    private func displayed(
        text: String,
        isStreaming: Bool = false,
        override: MarkdownDocument? = nil,
        immediate: MarkdownDocument? = nil,
        parsed: StreamMarkdownParsedDocument? = nil
    ) -> MarkdownDocument? {
        StreamMarkdownDocumentResolver.displayedDocument(
            text: text,
            isStreaming: isStreaming,
            override: override,
            immediate: immediate,
            parsed: parsed
        )
    }

    @Test("an immediately available committed document beats a stale parse")
    func immediateBeatsParsed() {
        let streaming = document(1)
        let committed = document(2)
        let text = "```swift\nlet value = 1"
        let result = displayed(
            text: text,
            immediate: committed,
            parsed: parsed(text, streaming, streaming: true)
        )
        #expect(result == committed)
    }

    @Test("empty text clears the previously parsed document")
    func emptyTextClearsDocument() {
        let stale = document(1)
        let result = displayed(
            text: "",
            parsed: parsed("old message", stale)
        )
        #expect(result != nil)
        #expect(result?.blocks.isEmpty == true)
        #expect(result?.rootIds.isEmpty == true)
    }

    @Test("changing to a cached committed body replaces the previous document")
    func cachedBodyReplacesPreviousDocument() {
        let previous = document(1)
        let cached = document(2)
        let result = displayed(
            text: "second message",
            immediate: cached,
            parsed: parsed("first message", previous)
        )
        #expect(result == cached)
    }

    @Test("an unrelated previous parse is not shown while a new body parses")
    func unrelatedParseIsNotShown() {
        let previous = document(1)
        let result = displayed(
            text: "second message",
            parsed: parsed("first message", previous)
        )
        #expect(result == nil)
    }

    @Test("a growing stream keeps its previous prefix parse across the throttle")
    func streamingPrefixStaysVisible() {
        let previous = document(1)
        let result = displayed(
            text: "first message with more tokens",
            isStreaming: true,
            parsed: parsed("first message", previous, streaming: true)
        )
        #expect(result == previous)
    }

    @Test("a growing stream does not show an unrelated previous message")
    func unrelatedStreamingParseIsNotShown() {
        let previous = document(1)
        let result = displayed(
            text: "another message",
            isStreaming: true,
            parsed: parsed("first message", previous, streaming: true)
        )
        #expect(result == nil)
    }

    @Test("a completed parse for the current text is displayed")
    func currentParseIsDisplayed() {
        let current = document(3)
        let result = displayed(
            text: "current message",
            parsed: parsed("current message", current)
        )
        #expect(result == current)
    }

    @Test("a host override is always rendered")
    func overrideAlwaysWins() {
        let override = document(9)
        let parsedDocument = document(1)
        #expect(displayed(text: "", override: override, parsed: parsed("x", parsedDocument)) == override)
        #expect(displayed(text: "other", override: override, immediate: document(2)) == override)
    }

    // MARK: - Large final body ending a stream

    /// A committed body past the synchronous parse limit: its committed parse
    /// is asynchronous, so the streaming prefix is the only document available
    /// for at least one frame after the stream ends.
    private func largeBody() -> String {
        String(repeating: "a large committed body token ", count: 512)
    }

    @Test("a large final body keeps its streaming prefix visible when the stream ends")
    func largeBodyStreamEndKeepsStreamingPrefix() {
        let final = largeBody()
        let prefix = String(final.prefix(final.count / 2))
        let streaming = document(11)
        // Pre-fix this resolved to nil (previously only a *streaming* render
        // retained the prefix), which rendered `Color.clear` at zero height
        // until the committed parse finished.
        let result = displayed(
            text: final,
            isStreaming: false,
            parsed: parsed(prefix, streaming, streaming: true)
        )
        #expect(result == streaming)
    }

    @Test("a large final body prefers the committed document over the streaming prefix")
    func largeBodyStreamEndPrefersCommittedDocument() {
        let final = largeBody()
        let prefix = String(final.prefix(final.count / 2))
        let committed = document(12)
        let result = displayed(
            text: final,
            isStreaming: false,
            immediate: committed,
            parsed: parsed(prefix, document(11), streaming: true)
        )
        #expect(result == committed)
    }

    @Test("stream end prefers a committed document over a current streaming parse")
    func streamEndPrefersCommittedOverCurrentStreamingParse() {
        let final = largeBody()
        let committed = document(13)
        let result = displayed(
            text: final,
            isStreaming: false,
            immediate: committed,
            parsed: parsed(final, document(14), streaming: true)
        )
        #expect(result == committed)
    }

    @Test("stream end does not retain an unrelated streaming parse")
    func streamEndDropsUnrelatedStreamingParse() {
        let result = displayed(
            text: "a different final body",
            isStreaming: false,
            parsed: parsed("some earlier body", document(15), streaming: true)
        )
        #expect(result == nil)
    }

    @Test("stream end does not retain a committed prefix parse")
    func streamEndDropsCommittedPrefix() {
        let result = displayed(
            text: "old body extended",
            isStreaming: false,
            parsed: parsed("old body", document(16))
        )
        #expect(result == nil)
    }

    // MARK: - Cache-hit writes

    @Test("a cache hit needs no state write because the committed body is displayed")
    func cacheHitNeedsNoStateWrite() {
        let committed = document(17)
        let text = "cached committed body"
        // `immediateDocument` already resolves the cached commit, so the body
        // renders it without any stored parse...
        #expect(displayed(text: text, immediate: committed) == committed)
        // ...and a stale parse cannot displace it, so the `.task` can skip the
        // `@State` write that would only re-render the same document.
        #expect(
            displayed(
                text: text,
                immediate: committed,
                parsed: parsed("previous message", document(18))
            ) == committed
        )
    }

    @Test("identical parse results compare equal so repeated writes are skipped")
    func identicalParseResultsCompareEqual() {
        let request = StreamMarkdownParseRequest(text: "body", isStreaming: false)
        let doc = document(19)
        #expect(
            StreamMarkdownParsedDocument(request: request, document: doc)
                == StreamMarkdownParsedDocument(request: request, document: doc)
        )
        #expect(
            StreamMarkdownParsedDocument(request: request, document: doc)
                != StreamMarkdownParsedDocument(
                    request: StreamMarkdownParseRequest(text: "body", isStreaming: true),
                    document: doc
                )
        )
        #expect(
            StreamMarkdownParsedDocument(request: request, document: doc)
                != StreamMarkdownParsedDocument(request: request, document: document(20))
        )
    }
}
