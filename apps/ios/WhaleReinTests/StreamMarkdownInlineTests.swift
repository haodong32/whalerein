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

    @Test("allowed links on image and math spans stay interactive")
    func linksOnImageAndMath() {
        let url = URL(string: "https://example.com/ref")!
        let allowed = MarkdownInlineLink(url: url.absoluteString, allowed: true)
        let spans = [
            span(.image(alt: "diagram", url: "https://example.com/d.png"), link: allowed),
            span(.text(value: " and ")),
            span(.math(latex: "E = mc^2"), link: allowed),
        ]
        let inline = InlineTextBuilder.make(
            spans,
            theme: .system,
            configuration: StreamMarkdownConfiguration(),
            baseFontSize: 17
        )
        #expect(inline.links == [
            StreamMarkdownInlineLink(text: "diagram", url: url),
            StreamMarkdownInlineLink(text: "E = mc^2", url: url),
        ])
        // The accessibility projection still spells the formula as LaTeX.
        #expect(inline.accessibilityText == "diagram and E = mc^2")
    }

    @Test("linked math keeps its link when a formula renderer is injected")
    func linkedMathWithRenderer() {
        var configuration = StreamMarkdownConfiguration()
        configuration.mathRenderer = SwiftMathRenderer()
        let url = URL(string: "https://example.com/formula")!
        let allowed = MarkdownInlineLink(url: url.absoluteString, allowed: true)
        let inline = InlineTextBuilder.make(
            [span(.math(latex: "x^2 + y^2"), link: allowed)],
            theme: .system,
            configuration: configuration,
            baseFontSize: 17
        )
        // Image-backed formula text cannot carry a link, so the linked
        // fallback renders the LaTeX and preserves the link.
        #expect(inline.links == [StreamMarkdownInlineLink(text: "x^2 + y^2", url: url)])
        #expect(inline.accessibilityText == "x^2 + y^2")
    }

    @Test("disallowed links stay inert on image and math spans")
    func disallowedLinksOnImageAndMath() {
        let disallowed = MarkdownInlineLink(url: "javascript:alert(1)", allowed: false)
        let spans = [
            span(.image(alt: "diagram", url: "https://example.com/d.png"), link: disallowed),
            span(.math(latex: "x^2"), link: disallowed),
        ]
        let inline = InlineTextBuilder.make(
            spans,
            theme: .system,
            configuration: StreamMarkdownConfiguration(),
            baseFontSize: 17
        )
        #expect(inline.links.isEmpty)
    }

    @Test("component copy exposes distinct table, collapse and task labels")
    func tableCollapseAndTaskLabels() {
        let copy = StreamMarkdownCopy()
        #expect(copy.copyTable == "Copy table")
        #expect(copy.copyTable != copy.copyCode)
        #expect(copy.showFewerRows == "Show fewer rows")
        #expect(copy.collapseCode == "Collapse")
        #expect(copy.collapseCode != copy.showFewerRows)
        #expect(copy.taskLabel(checked: true) == "Checked")
        #expect(copy.taskLabel(checked: false) == "Unchecked")
        #expect(copy.codeHeaderValue(for: nil) == "Plain text")
        #expect(copy.codeHeaderValue(for: "") == "Plain text")
        #expect(copy.codeHeaderValue(for: "swift") == "swift")
    }

    @Test("a details summary with math exposes the raw LaTeX accessibility text")
    func detailsSummaryMathAccessibility() {
        let withMath = StreamMarkdownDetailsSummaryContent(
            [span(.text(value: "Result ")), span(.math(latex: "x^2"))],
            theme: .system,
            configuration: StreamMarkdownConfiguration(),
            baseFontSize: 17
        )
        #expect(withMath.accessibilityText == "Result x^2")

        let plain = StreamMarkdownDetailsSummaryContent(
            [span(.text(value: "Summary"))],
            theme: .system,
            configuration: StreamMarkdownConfiguration(),
            baseFontSize: 17
        )
        #expect(plain.accessibilityText == nil)
    }

    @Test("the host localizes table, collapse and task copy labels")
    func hostLocalizesTableCollapseAndTaskCopy() {
        let copy = MarkdownView(text: "Body", messageId: "message-1").configuration.copy
        #expect(copy.copyCode == L10n.conversationCopyCode.string)
        #expect(copy.copyTable == L10n.conversationCopyTable.string)
        #expect(copy.collapseCode == L10n.conversationCollapseCode.string)
        #expect(copy.showFewerRows == L10n.conversationShowFewerRows.string)
        #expect(copy.wrapLines == L10n.conversationWrapLines.string)
        #expect(copy.scrollLines == L10n.conversationScrollLines.string)
        #expect(copy.expandCode(lineCount: 42) == String(format: L10n.conversationExpandCodeFormat.string, 42))
        #expect(copy.showAllRows(rowCount: 31) == String(format: L10n.conversationShowAllRowsFormat.string, 31))
        #expect(copy.fullScreen == L10n.conversationFullScreen.string)
        #expect(copy.copyLatex == L10n.conversationCopyLatex.string)
        #expect(copy.footnote == L10n.conversationFootnote.string)
        #expect(copy.image == L10n.conversationImage.string)
        #expect(copy.alertTitle(for: .note) == L10n.conversationAlertNote.string)
        #expect(copy.alertTitle(for: .tip) == L10n.conversationAlertTip.string)
        #expect(copy.alertTitle(for: .important) == L10n.conversationAlertImportant.string)
        #expect(copy.alertTitle(for: .warning) == L10n.conversationAlertWarning.string)
        #expect(copy.alertTitle(for: .caution) == L10n.conversationAlertCaution.string)
        #expect(copy.taskChecked == L10n.conversationTaskChecked.string)
        #expect(copy.taskUnchecked == L10n.conversationTaskUnchecked.string)
        #expect(copy.copyTable != copy.copyCode)
    }
}
