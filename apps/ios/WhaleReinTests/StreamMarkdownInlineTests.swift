// Inline projection for the flat span IR: plain-text projection, VoiceOver
// LaTeX spelling for formulas, CJK line breaking and image alt fallback.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("StreamMarkdown inline")
struct StreamMarkdownInlineTests {
    private func span(
        _ kind: MarkdownInlineKind,
        bold: Bool = false,
        italic: Bool = false,
        link: MarkdownInlineLink? = nil
    ) -> MarkdownInlineSpan {
        MarkdownInlineSpan(
            kind: kind,
            style: MarkdownInlineStyle(bold: bold, italic: italic, strikethrough: false),
            link: link
        )
    }

    @Test("the plain-text projection spells formulas and images for accessibility")
    func plainTextProjection() {
        let spans = [
            span(.text(value: "A ")),
            span(.code(value: "code")),
            span(.text(value: " and ")),
            span(.math(latex: "x^2")),
            span(.text(value: " then ")),
            span(.image(alt: "diagram", url: "https://example.com/d.png")),
        ]
        let configuration = StreamMarkdownConfiguration()
        #expect(InlineTextBuilder.plainText(spans, configuration: configuration) == "A code and x^2 then diagram")
    }

    @Test("an empty image alt falls back to the localized label")
    func emptyImageAlt() {
        var configuration = StreamMarkdownConfiguration()
        configuration.copy.image = "Picture"
        let spans = [span(.image(alt: "", url: "https://example.com/d.png"))]
        #expect(InlineTextBuilder.plainText(spans, configuration: configuration) == "Picture")
    }

    @Test("plain content has no accessibility override")
    func noMathAccessibilityOverride() {
        let spans = [span(.text(value: "plain ")), span(.code(value: "code"))]
        let inline = InlineTextBuilder.make(
            spans,
            theme: .system,
            configuration: StreamMarkdownConfiguration(),
            baseFontSize: 17
        )
        #expect(inline.accessibilityText == nil)
        #expect(!inline.containsMath)
    }

    @Test("formulas make the run read as raw LaTeX instead of an image")
    func mathAccessibilityText() {
        let spans = [
            span(.text(value: "Energy ")),
            span(.math(latex: "E = mc^2")),
            span(.text(value: " holds.")),
        ]
        let inline = InlineTextBuilder.make(
            spans,
            theme: .system,
            configuration: StreamMarkdownConfiguration(),
            baseFontSize: 17
        )
        #expect(inline.containsMath)
        #expect(inline.accessibilityText == "Energy E = mc^2 holds.")
    }

    @Test("soft breaks collapse to a space between Latin words")
    func softBreakLatin() {
        let spans = [
            span(.text(value: "line one")),
            span(.softBreak),
            span(.text(value: "line two")),
        ]
        #expect(InlineTextBuilder.plainText(spans, configuration: StreamMarkdownConfiguration()) == "line one line two")
    }

    @Test("soft breaks between CJK characters add no space")
    func softBreakCJK() {
        let spans = [
            span(.text(value: "你好")),
            span(.softBreak),
            span(.text(value: "世界")),
            span(.math(latex: "x")),
        ]
        let inline = InlineTextBuilder.make(
            spans,
            theme: .system,
            configuration: StreamMarkdownConfiguration(),
            baseFontSize: 17
        )
        // Math forces the accessibility projection; CJK soft-break handling
        // must not insert a Latin space between the characters.
        #expect(inline.accessibilityText == "你好世界x")
    }

    @Test("hard breaks keep a newline")
    func hardBreak() {
        let spans = [span(.text(value: "a")), span(.hardBreak), span(.text(value: "b"))]
        #expect(InlineTextBuilder.plainText(spans, configuration: StreamMarkdownConfiguration()) == "a\nb")
    }

    @Test("footnote references and disallowed links stay plain content")
    func footnoteAndLinkProjection() {
        let disallowed = MarkdownInlineLink(url: "javascript:alert(1)", allowed: false)
        let allowed = MarkdownInlineLink(url: "https://example.com", allowed: true)
        let spans = [
            span(.text(value: "read "), link: allowed),
            span(.text(value: " this"), link: disallowed),
            span(.footnoteRef(label: "1")),
        ]
        let inline = InlineTextBuilder.make(
            spans,
            theme: .system,
            configuration: StreamMarkdownConfiguration(),
            baseFontSize: 17
        )
        // No maths, so no accessibility override; the text still contains the
        // label rather than a URL.
        #expect(inline.accessibilityText == nil)
        #expect(InlineTextBuilder.plainText(spans, configuration: StreamMarkdownConfiguration()) == "read  this1")
    }

    @Test("component copy formats the fold and alert labels")
    func copyFormatting() {
        let copy = StreamMarkdownCopy()
        #expect(copy.expandCode(lineCount: 42) == "Show all 42 lines")
        #expect(copy.showAllRows(rowCount: 31) == "Show all 31 rows")
        #expect(copy.alertTitle(for: .note) == "Note")
        #expect(copy.alertTitle(for: .tip) == "Tip")
        #expect(copy.alertTitle(for: .important) == "Important")
        #expect(copy.alertTitle(for: .warning) == "Warning")
        #expect(copy.alertTitle(for: .caution) == "Caution")
    }

    @Test("formula text is read as LaTeX even when a renderer is injected")
    func mathAccessibilityWithRenderer() {
        var configuration = StreamMarkdownConfiguration()
        configuration.mathRenderer = SwiftMathRenderer()
        let spans = [span(.math(latex: "\\frac{a}{b}"))]
        let inline = InlineTextBuilder.make(
            spans,
            theme: .system,
            configuration: configuration,
            baseFontSize: 17
        )
        #expect(inline.accessibilityText == "\\frac{a}{b}")
    }
}
