// Code styling and code-line layout.
//
// These assertions keep the old `CodeHighlighterTests` semantics without a
// client-side highlighter: the Rust engine returns UTF-8 byte spans, the theme
// maps semantic kinds to colours, and the line model slices spans per row for
// the soft-wrap and diff modes. Synthetic code only.

import Foundation
import SwiftUI
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("StreamMarkdown code")
struct CodeHighlighterTests {
    private func testTheme() -> StreamMarkdownTheme {
        var theme = StreamMarkdownTheme.system
        theme.syntax = StreamMarkdownSyntaxColors(
            keyword: .red,
            type: .orange,
            function: .yellow,
            method: .green,
            property: .mint,
            variable: .teal,
            parameter: .cyan,
            string: .blue,
            escape: .indigo,
            number: .purple,
            constant: .pink,
            comment: .gray,
            operator: .brown,
            punctuation: .black,
            attribute: .red,
            tag: .orange,
            diffAdd: .green,
            diffDelete: .red,
            diffHunk: .blue
        )
        return theme
    }

    @Test("semantic spans colour the matching run and preserve every character")
    func highlightedCodePreservesText() {
        let theme = testTheme()
        let content = "// 注释 😀\nlet value = 42"
        let lineTwoStart = UInt32("// 注释 😀\n".utf8.count)
        let spans = [
            MarkdownHighlightSpan(start: lineTwoStart, end: lineTwoStart + 3, kind: .keyword),
            MarkdownHighlightSpan(start: 0, end: 2, kind: .comment),
        ]
        let attributed = theme.highlightedCode(content, spans: spans)
        #expect(String(attributed.characters) == content)

        var keywordColor: Color?
        for run in attributed.runs where String(attributed[run.range].characters).contains("let") {
            keywordColor = run.foregroundColor
        }
        #expect(keywordColor == Color.red)
    }

    @Test("a span that splits a multi-byte scalar is skipped, not crashed on")
    func multibyteBoundaryTolerance() {
        let theme = testTheme()
        let content = "a😀b"
        // Offset 2 lands inside the four-byte emoji.
        let spans = [MarkdownHighlightSpan(start: 2, end: 4, kind: .string)]
        let attributed = theme.highlightedCode(content, spans: spans)
        #expect(String(attributed.characters) == content)
        #expect(attributed.runs.allSatisfy { $0.foregroundColor != Color.blue })
    }

    @Test("the UTF-8 index helper rejects offsets outside the string")
    func indexHelperBounds() {
        let text = "héllo"
        #expect(text.streamMarkdownIndex(utf8Offset: 0) == text.startIndex)
        #expect(text.streamMarkdownIndex(utf8Offset: text.utf8.count) == text.endIndex)
        #expect(text.streamMarkdownIndex(utf8Offset: -1) == nil)
        #expect(text.streamMarkdownIndex(utf8Offset: text.utf8.count + 1) == nil)
    }

    @Test("the line builder splits, numbers and rebases spans per line")
    func lineBuilderRebasesSpans() {
        let content = "a\nbb\nccc"
        let secondLineStart = UInt32("a\n".utf8.count)
        let lines = StreamMarkdownCodeLineBuilder.lines(
            content: content,
            spans: [MarkdownHighlightSpan(start: secondLineStart, end: secondLineStart + 2, kind: .keyword)],
            isDiff: false,
            addTint: .green,
            deleteTint: .red,
            hunkTint: .blue
        )
        #expect(lines.map(\.text) == ["a", "bb", "ccc"])
        #expect(lines.map(\.number) == [1, 2, 3])
        #expect(lines[1].spans.count == 1)
        #expect(lines[1].spans.first?.start == 0)
        #expect(lines[1].spans.first?.end == 2)
        #expect(lines[0].spans.isEmpty)
    }

    @Test("a trailing newline does not create a phantom line")
    func trailingNewline() {
        #expect(StreamMarkdownCodeLineBuilder.lines(
            content: "a\nb\n",
            spans: [],
            isDiff: false,
            addTint: .green,
            deleteTint: .red,
            hunkTint: .blue
        ).count == 2)
        #expect(StreamMarkdownCodeLineBuilder.lines(
            content: "",
            spans: [],
            isDiff: false,
            addTint: .green,
            deleteTint: .red,
            hunkTint: .blue
        ).isEmpty)
    }

    @Test("a span crossing a line break is clipped on both lines")
    func spanClipping() {
        let content = "abc\ndef"
        let lines = StreamMarkdownCodeLineBuilder.lines(
            content: content,
            spans: [MarkdownHighlightSpan(start: 1, end: 6, kind: .string)],
            isDiff: false,
            addTint: .green,
            deleteTint: .red,
            hunkTint: .blue
        )
        #expect(lines[0].spans.first?.start == 1)
        #expect(lines[0].spans.first?.end == 3)
        #expect(lines[1].spans.first?.start == 0)
        #expect(lines[1].spans.first?.end == 2)
    }

    @Test("diff modes tint added, removed and hunk lines")
    func diffTints() {
        let lines = StreamMarkdownCodeLineBuilder.lines(
            content: "+ added\n- removed\n@@ hunk @@\n context",
            spans: [],
            isDiff: true,
            addTint: .green,
            deleteTint: .red,
            hunkTint: .blue
        )
        #expect(lines.count == 4)
        #expect(lines[0].tint != nil)
        #expect(lines[1].tint != nil)
        #expect(lines[2].tint != nil)
        #expect(lines[3].tint == nil)
        #expect(lines[0].tint != lines[1].tint)
    }

    @Test("non-diff code is never tinted")
    func noTintOutsideDiff() {
        let lines = StreamMarkdownCodeLineBuilder.lines(
            content: "+ not a diff",
            spans: [],
            isDiff: false,
            addTint: .green,
            deleteTint: .red,
            hunkTint: .blue
        )
        #expect(lines.first?.tint == nil)
    }

    @Test("the diff highlighter styles code through the Rust engine")
    func rustDiffHighlighting() {
        let code = "+ added\n- removed"
        let attributed = CodeHighlighter.highlight(code, language: "diff")
        #expect(String(attributed.characters) == code)
        #expect(attributed.runs.contains { $0.foregroundColor != nil })
    }

    @Test("unknown languages still render the code text")
    func unknownLanguageStillRenders() {
        let attributed = CodeHighlighter.highlight("plain code", language: nil)
        #expect(String(attributed.characters) == "plain code")
    }
}

/// Pure-logic coverage for the code-block line layout (audit finding D4): the
/// renderer derives its rows and gutter from this value, so these assertions
/// cover row count, constant right-aligned gutter width, span clipping/rebasing
/// and trailing-newline handling without UI hosting.
@Suite("StreamMarkdown code line layout")
struct StreamMarkdownCodeLineLayoutTests {
    private func makeLayout(
        _ content: String,
        spans: [MarkdownHighlightSpan] = [],
        isDiff: Bool = false,
        digitWidth: CGFloat = StreamMarkdownCodeLineLayout.defaultDigitWidth
    ) -> StreamMarkdownCodeLineLayout {
        StreamMarkdownCodeLineLayout.make(
            content: content,
            spans: spans,
            isDiff: isDiff,
            addTint: .green,
            deleteTint: .red,
            hunkTint: .blue,
            digitWidth: digitWidth
        )
    }

    @Test("one row per source line, numbered in order, text preserved")
    func rowsMatchLines() {
        let content = "first\nsecond\nthird"
        let layout = makeLayout(content)
        #expect(layout.rowCount == 3)
        #expect(layout.lines.map(\.number) == [1, 2, 3])
        #expect(layout.lines.map(\.text).joined(separator: "\n") == content)

        let withTrailingNewline = makeLayout("first\nsecond\nthird\n")
        #expect(withTrailingNewline.rowCount == 3, "a trailing newline is not a phantom row")
        #expect(withTrailingNewline.lines.map(\.text).joined(separator: "\n") == content)

        #expect(makeLayout("").rowCount == 0)
    }

    @Test("the gutter width is one constant for every row")
    func gutterWidthIsConstant() {
        // A single gutter value covers the widest number, so rows 1...9 share
        // the same 1-digit width and rows 1...10 widen once, not per row.
        let nineRows = makeLayout(Array(repeating: "line", count: 9).joined(separator: "\n"))
        #expect(nineRows.gutterWidth == 8)
        #expect(Set(nineRows.lines.map { _ in nineRows.gutterWidth }).count == 1)

        let tenRows = makeLayout(Array(repeating: "line", count: 10).joined(separator: "\n"))
        #expect(tenRows.gutterWidth == 16)

        let hundredRows = makeLayout(Array(repeating: "x", count: 100).joined(separator: "\n"))
        #expect(hundredRows.gutterWidth == 24)

        // The width depends on the line count only, never on the line contents.
        let wideContent = makeLayout("x\n\(String(repeating: "y", count: 500))")
        #expect(wideContent.gutterWidth == 8)

        // The digit width is injectable so a different code font can reuse the
        // same layout rule.
        #expect(makeLayout("a\nb", digitWidth: 10).gutterWidth == 10)
        #expect(makeLayout(Array(repeating: "line", count: 10).joined(separator: "\n"), digitWidth: 10).gutterWidth == 20)
    }

    @Test("spans are clipped and rebased per row without dropping text")
    func spansClipAndRebase() {
        let content = "abc\ndef\nghi"
        let layout = makeLayout(
            content,
            spans: [
                MarkdownHighlightSpan(start: 1, end: 3, kind: .keyword),
                MarkdownHighlightSpan(start: 4, end: 9, kind: .string),
                MarkdownHighlightSpan(start: 10, end: 11, kind: .number),
            ]
        )
        #expect(layout.rowCount == 3)
        // Every rebased span fits inside its row's UTF-8 byte range.
        for line in layout.lines {
            let byteCount = UInt32(line.text.utf8.count)
            for span in line.spans {
                #expect(span.start < byteCount)
                #expect(span.end <= byteCount)
                #expect(span.start < span.end)
            }
        }
        #expect(layout.lines[0].spans.first?.start == 1)
        #expect(layout.lines[0].spans.first?.end == 3)
        #expect(layout.lines[1].spans.first?.start == 0)
        #expect(layout.lines[1].spans.first?.end == 3)
        #expect(layout.lines[2].spans.first?.start == 0)
        #expect(layout.lines[2].spans.first?.end == 1)
        // Reassembling the rows reproduces every byte of the source.
        #expect(layout.lines.map(\.text).joined(separator: "\n") == content)
    }

    @Test("diff tints are attached to the row, not to individual spans")
    func diffTintPerRow() {
        let layout = makeLayout("+ added\n- removed\n@@ hunk @@\n context", isDiff: true)
        #expect(layout.rowCount == 4)
        #expect(layout.lines[0].tint != nil)
        #expect(layout.lines[1].tint != nil)
        #expect(layout.lines[2].tint != nil)
        #expect(layout.lines[3].tint == nil)
        #expect(makeLayout("+ not a diff").lines[0].tint == nil)
    }

    @Test("the layout cache keys on span offsets and kinds, not only the count")
    func cachedLayoutDistinguishesSpans() {
        // Identical text and span count, different kinds: Swift keyword vs Go
        // string highlighting for the same run. The shape of the key alone used
        // to collide and return the first language's spans to the second.
        let kindContent = "package cacheKeyRegressionKind // stable"
        let keyword = MarkdownHighlightSpan(start: 0, end: 7, kind: .keyword)
        let string = MarkdownHighlightSpan(start: 0, end: 7, kind: .string)
        let keywordLayout = StreamMarkdownCodeLineLayout.cached(
            content: kindContent,
            spans: [keyword],
            isDiff: false,
            addTint: .green,
            deleteTint: .red,
            hunkTint: .blue
        )
        let stringLayout = StreamMarkdownCodeLineLayout.cached(
            content: kindContent,
            spans: [string],
            isDiff: false,
            addTint: .green,
            deleteTint: .red,
            hunkTint: .blue
        )
        #expect(keywordLayout.lines.first?.spans == [keyword])
        #expect(stringLayout.lines.first?.spans == [string])

        // Same text, count and kind, different byte offsets also need distinct
        // entries.
        let offsetContent = "let cacheKeyRegressionOffset = 1 // stable"
        let first = MarkdownHighlightSpan(start: 0, end: 3, kind: .keyword)
        let second = MarkdownHighlightSpan(start: 4, end: 7, kind: .keyword)
        let firstLayout = StreamMarkdownCodeLineLayout.cached(
            content: offsetContent,
            spans: [first],
            isDiff: false,
            addTint: .green,
            deleteTint: .red,
            hunkTint: .blue
        )
        let secondLayout = StreamMarkdownCodeLineLayout.cached(
            content: offsetContent,
            spans: [second],
            isDiff: false,
            addTint: .green,
            deleteTint: .red,
            hunkTint: .blue
        )
        #expect(firstLayout.lines.first?.spans == [first])
        #expect(secondLayout.lines.first?.spans == [second])
    }
}
