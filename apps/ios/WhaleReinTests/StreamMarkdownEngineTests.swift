// Engine contract for the Rust-backed StreamMarkdown parser: block/inline
// projection, link/image safety, streaming close flags and the committed-parse
// cache that keeps long transcripts from reparsing message bodies.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("StreamMarkdown engine", .serialized)
struct StreamMarkdownEngineTests {
    private func options(streaming: Bool = false) -> MarkdownParseOptions {
        var options = defaultMarkdownParseOptions()
        options.streaming = streaming
        return options
    }

    private func roots(_ document: MarkdownDocument) -> [MarkdownBlock] {
        document.rootIds.compactMap { id in
            let index = Int(id)
            guard document.blocks.indices.contains(index) else { return nil }
            return document.blocks[index]
        }
    }

    @Test("plain text parses to one paragraph with styled inline spans")
    func paragraphInlineSpans() {
        let document = StreamMarkdownEngine.parse("Hello **bold** and *soft*.", options: options())
        #expect(document.blocks.count == 1)
        guard case .paragraph(let inlines)? = roots(document).first?.kind else {
            Issue.record("expected a paragraph")
            return
        }
        let bold = inlines.first { span in
            if case .text(let value) = span.kind { return value == "bold" && span.style.bold }
            return false
        }
        #expect(bold != nil)
        let italic = inlines.first { span in
            if case .text(let value) = span.kind { return value == "soft" && span.style.italic }
            return false
        }
        #expect(italic != nil)
    }

    @Test("empty input parses to an empty document")
    func emptyDocument() {
        #expect(StreamMarkdownEngine.parse("", options: options()).blocks.isEmpty)
        #expect(StreamMarkdownEngine.parse("", options: options()).rootIds.isEmpty)
    }

    @Test("only allow-listed link schemes are interactive")
    func linkPolicy() {
        let document = StreamMarkdownEngine.parse(
            "see [docs](https://example.com) and [bad](javascript:alert(1))",
            options: options()
        )
        guard case .paragraph(let inlines)? = roots(document).first?.kind else {
            Issue.record("expected a paragraph")
            return
        }
        let links = inlines.compactMap(\.link)
        #expect(links.contains { $0.url == "https://example.com" && $0.allowed })
        #expect(links.contains { $0.url.contains("javascript") && !$0.allowed })
    }

    @Test("remote images keep only alt text and a URL in the IR")
    func imagePolicy() {
        let document = StreamMarkdownEngine.parse(
            "Before ![a diagram](https://example.com/diagram.png) after",
            options: options()
        )
        guard case .paragraph(let inlines)? = roots(document).first?.kind else {
            Issue.record("expected a paragraph")
            return
        }
        let images = inlines.compactMap { span -> (String, String)? in
            if case .image(let alt, let url) = span.kind { return (alt, url) }
            return nil
        }
        #expect(images.count == 1)
        #expect(images.first?.0 == "a diagram")
        #expect(images.first?.1 == "https://example.com/diagram.png")
        // The component renders `alt` only; nothing in the IR triggers a fetch.
        #expect(InlineTextBuilder.plainText(inlines, configuration: StreamMarkdownConfiguration()) == "Before a diagram after")
    }

    @Test("fenced code keeps its language, content and highlighter spans")
    func codeBlockProjection() {
        let text = """
        Before.

        ```swift
        let value = 42
        ```

        After.
        """
        let document = StreamMarkdownEngine.parse(text, options: options())
        let code = roots(document).first { block in
            if case .code = block.kind { return true }
            return false
        }
        guard case .code(let language, let content, _, let isClosed)? = code?.kind else {
            Issue.record("expected a code block")
            return
        }
        #expect(language == "swift")
        #expect(content.trimmingCharacters(in: .newlines) == "let value = 42")
        #expect(isClosed)
    }

    @Test("a streaming unterminated fence is flagged open; committed input closes at EOF")
    func streamingCodeFlag() {
        let text = "```swift\nlet value = 1"
        let streaming = StreamMarkdownEngine.parse(text, options: options(streaming: true))
        let closed = StreamMarkdownEngine.parse(text, options: options(streaming: false))
        let streamingCode = roots(streaming).first { block in
            if case .code = block.kind { return true }
            return false
        }
        guard case .code(_, _, _, let isClosed)? = streamingCode?.kind else {
            Issue.record("expected a streaming code block")
            return
        }
        #expect(!isClosed)
        let committedCode = roots(closed).first { block in
            if case .code = block.kind { return true }
            return false
        }
        guard case .code(_, _, _, let committedIsClosed)? = committedCode?.kind else {
            Issue.record("a committed fence open at EOF is still a code block")
            return
        }
        #expect(committedIsClosed, "only streaming mode reports an open fence")
    }

    @Test("math can be disabled through the parse options")
    func mathOption() {
        let text = "An inline $x + 1$ formula."
        var enabled = options()
        enabled.enableMath = true
        var disabled = options()
        disabled.enableMath = false
        let withMath = StreamMarkdownEngine.parse(text, options: enabled)
        let withoutMath = StreamMarkdownEngine.parse(text, options: disabled)
        let mathInlines = roots(withMath).flatMap { block -> [MarkdownInlineSpan] in
            if case .paragraph(let inlines) = block.kind { return inlines }
            return []
        }
        let plainInlines = roots(withoutMath).flatMap { block -> [MarkdownInlineSpan] in
            if case .paragraph(let inlines) = block.kind { return inlines }
            return []
        }
        #expect(mathInlines.contains { span in
            if case .math = span.kind { return true }
            return false
        })
        #expect(!plainInlines.contains { span in
            if case .math = span.kind { return true }
            return false
        })
    }

    @Test("the diff highlighter is always registered")
    func diffHighlighting() {
        let spans = StreamMarkdownEngine.highlight("+ added\n- removed\n@@ hunk @@", language: "diff")
        #expect(spans.contains { $0.kind == .diffAdd })
        #expect(spans.contains { $0.kind == .diffDelete })
        #expect(spans.contains { $0.kind == .diffHunk })
    }

    @Test("unknown languages return no spans instead of failing")
    func unknownLanguage() {
        #expect(StreamMarkdownEngine.highlight("some code", language: "not-a-language").isEmpty)
        #expect(StreamMarkdownEngine.highlight("", language: "swift").isEmpty)
    }

    @Test("committed parses are cached and streaming parses are not")
    func committedParseCache() {
        StreamMarkdownEngine.resetCacheForTesting()
        let body = "## Heading\n\nA **long** body."
        #expect(StreamMarkdownEngine.cachedDocument(body, options: options()) == nil)
        let first = StreamMarkdownEngine.parseCommitted(body, options: options())
        #expect(StreamMarkdownEngine.cachedDocument(body, options: options()) != nil)
        let second = StreamMarkdownEngine.parseCommitted(body, options: options())
        #expect(first.rootIds == second.rootIds)

        _ = StreamMarkdownEngine.parse(body, options: options(streaming: true))
        _ = StreamMarkdownEngine.parse(body, options: options(streaming: true))
        #expect(
            StreamMarkdownEngine.cachedDocument(body, options: options(streaming: true)) == nil,
            "streaming intermediates must never be cached"
        )
    }

    @Test("the cache-only lookup misses before the first committed parse")
    func cachedLookup() {
        StreamMarkdownEngine.resetCacheForTesting()
        let body = "A cached committed body."
        #expect(StreamMarkdownEngine.cachedDocument(body, options: options()) == nil)
        _ = StreamMarkdownEngine.parseCommitted(body, options: options())
        #expect(StreamMarkdownEngine.cachedDocument(body, options: options()) != nil)
        #expect(StreamMarkdownEngine.cachedDocument(body, options: options(streaming: true)) == nil)
    }

    @Test("the cache separates documents parsed with different options")
    func cacheSeparatesOptions() {
        StreamMarkdownEngine.resetCacheForTesting()
        let body = "A $x$ formula."
        var enabled = options()
        enabled.enableMath = true
        var disabled = options()
        disabled.enableMath = false
        _ = StreamMarkdownEngine.parseCommitted(body, options: enabled)
        #expect(StreamMarkdownEngine.cachedDocument(body, options: enabled) != nil)
        #expect(StreamMarkdownEngine.cachedDocument(body, options: disabled) == nil)
        _ = StreamMarkdownEngine.parseCommitted(body, options: disabled)
        #expect(StreamMarkdownEngine.cachedDocument(body, options: disabled) != nil)
    }

    @Test("purgeAll drops the identity's cached documents and resets the statistics")
    func purgeAllClearsIdentityScopedDocuments() {
        StreamMarkdownEngine.resetCacheForTesting()
        let body = "A committed body cached for the signed-in identity."
        _ = StreamMarkdownEngine.parseCommitted(body, options: options())
        #expect(StreamMarkdownEngine.cachedDocument(body, options: options()) != nil)

        StreamMarkdownEngine.purgeAll()

        #expect(
            StreamMarkdownEngine.cachedDocument(body, options: options()) == nil,
            "identity exit must not leave the identity's documents behind"
        )
        // Other Swift Testing suites parse through the same process-wide cache
        // in parallel, so only the statistic reset is read immediately after the
        // purge; cache-hit proofs elsewhere use one-sided deltas.
        #expect(StreamMarkdownEngine.cacheStatistics() == (hits: 0, misses: 0))

        _ = StreamMarkdownEngine.parseCommitted(body, options: options())
        #expect(StreamMarkdownEngine.cachedDocument(body, options: options()) != nil)
    }

    @Test("option variants never alias in the hashed cache key")
    func optionVariantsDoNotAlias() {
        StreamMarkdownEngine.resetCacheForTesting()
        let body = "| a | b |\n| - | - |\n| 1 | 2 |"
        var tables = options()
        tables.enableTables = true
        tables.enabledLanguages = ["swift"]
        tables.allowedLinkSchemes = ["https"]
        var noTables = options()
        noTables.enableTables = false
        noTables.enabledLanguages = ["rust"]
        noTables.allowedLinkSchemes = ["http"]

        _ = StreamMarkdownEngine.parseCommitted(body, options: tables)
        #expect(StreamMarkdownEngine.cachedDocument(body, options: tables) != nil)
        #expect(
            StreamMarkdownEngine.cachedDocument(body, options: noTables) == nil,
            "a different option set must not be served the other variant's document"
        )

        _ = StreamMarkdownEngine.parseCommitted(body, options: noTables)
        #expect(StreamMarkdownEngine.cachedDocument(body, options: noTables) != nil)
        #expect(StreamMarkdownEngine.cachedDocument(body, options: options(streaming: true)) == nil)
    }

    @Test("a very large committed body is parsed once and then served from the cache")
    func largeCommittedBodyCache() {
        StreamMarkdownEngine.resetCacheForTesting()
        let paragraph = "Paragraph with **bold**, *soft* and `code` text.\n\n"
        let body = String(repeating: paragraph, count: 2_500)
        #expect(body.utf8.count > 100_000)

        let first = StreamMarkdownEngine.parseCommitted(body, options: options())
        #expect(first.blocks.count >= 2_500)
        #expect(StreamMarkdownEngine.cachedDocument(body, options: options()) == first)

        // Concurrent suites share the statistics, so the cache-hit proof is a
        // one-sided delta: only our repeated parse can add the hit in this
        // window, and nothing in the test target resets the statistics except
        // this serialized suite.
        let hitsBefore = StreamMarkdownEngine.cacheStatistics().hits
        let second = StreamMarkdownEngine.parseCommitted(body, options: options())
        let hitsAfter = StreamMarkdownEngine.cacheStatistics().hits
        #expect(second == first)
        #expect(hitsAfter >= hitsBefore + 1, "the repeated parse must be served from the cache")
    }
}
