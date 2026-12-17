// StreamMarkdown iOS performance benchmarks (plan section 8.2, layer 2).
//
// These are XCTest `measure` benchmarks with `XCTClockMetric` and
// `XCTMemoryMetric`, not unit tests: they are gated behind the
// `WHALEREIN_STREAM_MARKDOWN_BENCHMARKS=1` environment variable
// (`XCTSkipUnless`), so normal `./repo test ios-unit` runs stay fast. Run them
// explicitly, for example:
//
//   TEST_RUNNER_WHALEREIN_STREAM_MARKDOWN_BENCHMARKS=1 xcodebuild test \
//     -project apps/ios/WhaleRein.xcodeproj -scheme WhaleRein \
//     -destination 'id=<simulator-udid>' \
//     -only-testing:WhaleReinTests/StreamMarkdownBenchmarkTests \
//     CODE_SIGNING_ALLOWED=NO -resultBundlePath /tmp/stream-markdown-bench.xcresult
//
// Every benchmark also records an average in milliseconds as an `XCTAttachment`
// (`STREAM_MARKDOWN_BENCH …`) so the numbers are retrievable from the result
// bundle. Fixtures are synthetic text only.

import Foundation
import SwiftUI
import XCTest
import WhaleReinMobile
@testable import WhaleRein

final class StreamMarkdownBenchmarkTests: XCTestCase {
    private static let gateVariable = "WHALEREIN_STREAM_MARKDOWN_BENCHMARKS"

    override func setUpWithError() throws {
        try XCTSkipUnless(
            ProcessInfo.processInfo.environment[Self.gateVariable] == "1",
            "Set \(Self.gateVariable)=1 to run the StreamMarkdown benchmarks"
        )
    }

    // MARK: - UniFFI parse round-trip (~10 KB)

    func testParseTypicalDocumentRoundTrip() {
        let text = Self.typicalDocument()
        XCTAssertGreaterThan(text.utf8.count, 9_000, "fixture should model a ~10 KB reply")
        let options = defaultMarkdownParseOptions()
        let document = parseMarkdown(text: text, options: options)
        XCTAssertGreaterThan(document.rootIds.count, 10)

        recordMilliseconds("parse_typical_10kb") {
            _ = parseMarkdown(text: text, options: options)
        }
        measure(metrics: [XCTClockMetric(), XCTMemoryMetric()]) {
            _ = parseMarkdown(text: text, options: options)
        }
    }

    // MARK: - Rust highlighting of a ~2 KB snippet

    func testHighlightRustSnippet() {
        let code = Self.rustSnippet()
        XCTAssertGreaterThan(code.utf8.count, 1_500, "fixture should model a ~2 KB snippet")
        XCTAssertLessThan(code.utf8.count, 3_000)
        XCTAssertFalse(highlightCode(code: code, language: "rust").isEmpty)

        recordMilliseconds("highlight_rust_2kb") {
            _ = highlightCode(code: code, language: "rust")
        }
        measure(metrics: [XCTClockMetric(), XCTMemoryMetric()]) {
            _ = highlightCode(code: code, language: "rust")
        }
    }

    // MARK: - 100-step streaming reparse

    func testStreamingReparseOneHundredSteps() {
        let prefixes = Self.streamingPrefixes()
        XCTAssertEqual(prefixes.count, 100)
        for (previous, next) in zip(prefixes, prefixes.dropFirst()) {
            let appended = next.utf8.count - previous.utf8.count
            XCTAssertTrue((20...40).contains(appended), "each simulated append should be 20-40 bytes, got \(appended)")
        }
        XCTAssertEqual(prefixes.last?.utf8.count, prefixes.last?.count)
        var streaming = defaultMarkdownParseOptions()
        streaming.streaming = true

        // A fence that is open mid-stream must be `is_closed == false` and become
        // closed once the trailing fence arrives; that is the streaming contract
        // the renderer relies on to avoid layout jumps.
        var sawOpenFence = false
        var sawClosedFence = false
        for prefix in prefixes {
            let document = parseMarkdown(text: prefix, options: streaming)
            for block in document.blocks {
                if case .code(_, _, _, let isClosed) = block.kind {
                    if isClosed { sawClosedFence = true } else { sawOpenFence = true }
                }
            }
        }
        XCTAssertTrue(sawOpenFence, "the growing fence should be open at some step")
        XCTAssertTrue(sawClosedFence, "the closed fence should be reported after its terminator")
        XCTAssertFalse(prefixes.contains { $0.isEmpty })

        recordMilliseconds("streaming_step_100_parses", iterations: 10) {
            for prefix in prefixes {
                _ = parseMarkdown(text: prefix, options: streaming)
            }
        }
        measure(metrics: [XCTClockMetric()]) {
            for prefix in prefixes {
                _ = parseMarkdown(text: prefix, options: streaming)
            }
        }

        // Layer-level cache contract: streaming intermediates never enter the
        // committed-document cache, and the settled document is parsed once and
        // then served from the cache (the "closed code block" stability the plan
        // requires of the on-device path).
        let finalText = prefixes[prefixes.count - 1]
        var committed = defaultMarkdownParseOptions()
        committed.streaming = false
        StreamMarkdownEngine.resetCacheForTesting()
        for prefix in prefixes {
            _ = StreamMarkdownEngine.parse(prefix, options: streaming)
        }
        let streamingStats = StreamMarkdownEngine.cacheStatistics()
        XCTAssertEqual(streamingStats.hits, 0, "streaming documents must not be cached")
        XCTAssertEqual(streamingStats.misses, prefixes.count)
        XCTAssertNil(StreamMarkdownEngine.cachedDocument(finalText, options: committed))

        _ = StreamMarkdownEngine.parseCommitted(finalText, options: committed)
        _ = StreamMarkdownEngine.parseCommitted(finalText, options: committed)
        let committedStats = StreamMarkdownEngine.cacheStatistics()
        XCTAssertEqual(committedStats.misses, prefixes.count + 1, "one cache fill for the settled document")
        XCTAssertEqual(committedStats.hits, 1, "the repeated committed render is a cache hit")
        XCTAssertNotNil(StreamMarkdownEngine.cachedDocument(finalText, options: committed))
    }

    // MARK: - Inline composition

    func testInlineTextComposition() {
        let spans = Self.inlineSpans()
        let configuration = StreamMarkdownConfiguration()
        var composed: StreamMarkdownInlineText?
        recordMilliseconds("inline_composition") {
            composed = InlineTextBuilder.make(
                spans,
                theme: .system,
                configuration: configuration,
                baseFontSize: 17
            )
        }
        XCTAssertNotNil(composed?.accessibilityText, "the fixture contains inline maths")
        measure(metrics: [XCTClockMetric(), XCTMemoryMetric()]) {
            _ = InlineTextBuilder.make(
                spans,
                theme: .system,
                configuration: configuration,
                baseFontSize: 17
            )
        }
    }

    // MARK: - SwiftMath cold vs warm cache

    func testSwiftMathRendererColdCache() throws {
        try XCTSkipUnless(
            SwiftMathRenderer.isAvailable,
            "SwiftMath is not linked into this build; formula rendering benchmarks are unavailable"
        )
        // Cold: a fresh renderer typesets every formula once.
        recordMilliseconds("math_render_cold_8_formulas", iterations: 3) {
            let renderer = SwiftMathRenderer()
            for index in 0..<8 {
                _ = renderer.inlineImage(for: "x^{\(index)} + y_{\(index)}", fontSize: 17)
            }
        }
        measure(metrics: [XCTClockMetric(), XCTMemoryMetric()]) {
            let renderer = SwiftMathRenderer()
            for index in 0..<8 {
                _ = renderer.inlineImage(for: "x^{\(index)} + y_{\(index)}", fontSize: 17)
            }
        }
    }

    func testSwiftMathRendererWarmCache() throws {
        try XCTSkipUnless(
            SwiftMathRenderer.isAvailable,
            "SwiftMath is not linked into this build; formula rendering benchmarks are unavailable"
        )
        // Warm: identical (latex, size) lookups must be cache hits.
        let warm = SwiftMathRenderer()
        _ = warm.inlineImage(for: "\\sum_{i=1}^{n} i^2", fontSize: 17)
        XCTAssertEqual(warm.renderCount(), 1)
        recordMilliseconds("math_render_warm_hits", iterations: 20) {
            for _ in 0..<8 {
                _ = warm.inlineImage(for: "\\sum_{i=1}^{n} i^2", fontSize: 17)
            }
        }
        measure(metrics: [XCTClockMetric()]) {
            for _ in 0..<8 {
                _ = warm.inlineImage(for: "\\sum_{i=1}^{n} i^2", fontSize: 17)
            }
        }
        XCTAssertEqual(warm.renderCount(), 1, "warm lookups must not re-typeset")
    }

    // MARK: - Measurement helpers

    @discardableResult
    private func recordMilliseconds(
        _ name: String,
        iterations: Int = 20,
        _ body: () -> Void
    ) -> Double {
        // Warm-up outside the measured window so first-use costs (lazy registry
        // init, font loading) do not dominate the reported average.
        for _ in 0..<max(1, iterations / 4) { body() }
        let start = CFAbsoluteTimeGetCurrent()
        for _ in 0..<iterations { body() }
        let milliseconds = (CFAbsoluteTimeGetCurrent() - start) * 1_000 / Double(iterations)
        let record = String(
            format: "STREAM_MARKDOWN_BENCH %@ avg_ms=%.4f iterations=%d",
            name,
            milliseconds,
            iterations
        )
        let attachment = XCTAttachment(string: record)
        attachment.name = "bench-\(name)"
        attachment.lifetime = .keepAlways
        add(attachment)
        return milliseconds
    }

    // MARK: - Synthetic fixtures

    private static func typicalDocument() -> String {
        var parts: [String] = [
            "# StreamMarkdown benchmark document",
            "",
            "A synthetic assistant reply with **bold**, *italic*, ~~strike~~, `inline code`, "
                + "[a link](https://example.com/docs), an inline formula $E = mc^2$, and an image "
                + "![diagram](https://example.com/diagram.png).",
            "",
            "## Nested structure",
            "",
            "1. First ordered item",
            "   - nested bullet",
            "   - [x] completed task",
            "   - [ ] pending task",
            "2. Second ordered item",
            "",
            "> [!NOTE]",
            "> Quoted guidance block.",
            "",
            "<details><summary>More detail</summary>",
            "",
            "Hidden paragraph.",
            "",
            "</details>",
            "",
            "$$\\int_0^1 x^2 dx = \\frac{1}{3}$$",
            "",
            "```swift",
            "struct Renderer {",
            "    let blocks: [Block]",
            "    func render() -> String {",
            "        blocks.map(\\.text).joined()",
            "    }",
            "}",
            "```",
            "",
            "| Name | Value | Notes |",
            "| :--- | ---: | :---: |",
            "| alpha | 1 | first |",
            "| beta | 2 | second |",
            "| gamma | 3 | third |",
            "| delta | 4 | fourth |",
            "",
            "```rust",
            "fn main() {",
            "    let values: Vec<u32> = (0..8).collect();",
            "    println!(\"{:?}\", values);",
            "}",
            "```",
            "",
            "```bash",
            "for file in src/*.swift; do",
            "  wc -l \"$file\"",
            "done",
            "```",
            "",
            "| Check | Result |",
            "| --- | --- |",
            "| parse | ok |",
            "| render | ok |",
            "",
            "[^1]: Footnote text.",
            "",
        ]
        while parts.joined(separator: "\n").utf8.count < 10_000 {
            parts.append(
                "Paragraph \(parts.count) with enough filler words to model a real assistant response "
                    + "and keep the document around ten kilobytes in size. It also exercises wrapping and "
                    + "inline emphasis like **strong** text."
            )
            parts.append("")
        }
        return parts.joined(separator: "\n")
    }

    private static func rustSnippet() -> String {
        var lines: [String] = ["use std::collections::HashMap;", "", "pub fn summarize(input: &[u32]) -> HashMap<u32, usize> {"]
        for index in 0..<18 {
            lines.append("    let key_\(index) = input.iter().filter(|value| **value > \(index)).count();")
            lines.append("    totals.insert(key_\(index), \(index));")
        }
        lines.append("    totals")
        lines.append("}")
        return lines.joined(separator: "\n")
    }

    private static func streamingPrefixes() -> [String] {
        var lines = ["Intro paragraph before the fence.", "", "```rust"]
        for index in 0..<120 {
            lines.append("let value_\(index) = \(index) * 2;")
        }
        lines.append("```")
        lines.append("")
        lines.append("Trailing paragraph after the fence.")
        let full = lines.joined(separator: "\n")
        // Split the whole fixture into exactly 100 token-sized appends; the
        // chunk size stays in the 20-40 byte range the plan models for a
        // streaming transcript.
        let characters = Array(full)
        let steps = 100
        let base = characters.count / steps
        let remainder = characters.count % steps
        var prefixes: [String] = []
        var cursor = 0
        for step in 0..<steps {
            cursor = step == steps - 1 ? characters.count : cursor + base + (step < remainder ? 1 : 0)
            prefixes.append(String(characters[0..<cursor]))
        }
        return prefixes
    }

    private static func inlineSpans() -> [MarkdownInlineSpan] {
        var spans: [MarkdownInlineSpan] = []
        for index in 0..<12 {
            spans.append(
                MarkdownInlineSpan(
                    kind: .text(value: "run \(index) "),
                    style: MarkdownInlineStyle(bold: index.isMultiple(of: 2), italic: false, strikethrough: false),
                    link: nil
                )
            )
            spans.append(
                MarkdownInlineSpan(
                    kind: .code(value: "value_\(index)"),
                    style: MarkdownInlineStyle(bold: false, italic: false, strikethrough: false),
                    link: nil
                )
            )
            spans.append(
                MarkdownInlineSpan(
                    kind: .math(latex: "x_{\(index)}^2"),
                    style: MarkdownInlineStyle(bold: false, italic: false, strikethrough: false),
                    link: nil
                )
            )
            spans.append(
                MarkdownInlineSpan(
                    kind: .text(value: " then "),
                    style: MarkdownInlineStyle(bold: false, italic: false, strikethrough: false),
                    link: MarkdownInlineLink(url: "https://example.com/\(index)", allowed: true)
                )
            )
            spans.append(
                MarkdownInlineSpan(
                    kind: .softBreak,
                    style: MarkdownInlineStyle(bold: false, italic: false, strikethrough: false),
                    link: nil
                )
            )
        }
        return spans
    }
}
