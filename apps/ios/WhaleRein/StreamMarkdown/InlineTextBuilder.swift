// Converts the flat `[MarkdownInlineSpan]` arena into a composable `Text`.
//
// Spans are deliberately non-recursive: style flags, a link and a kind can be
// combined freely (bold link, code inside a link, bold inline formula). The
// builder also produces the accessibility string VoiceOver needs when a formula
// is rendered as an image — the requirement is to read the raw LaTeX rather
// than announce an unnamed image.

import SwiftUI
import WhaleReinMobile

/// Rendered inline content plus its accessibility projection.
struct StreamMarkdownInlineText {
    let text: Text
    /// Non-nil only when the content contains math: the whole accessible string
    /// with formulas spelled as raw LaTeX.
    let accessibilityText: String?

    var containsMath: Bool { accessibilityText != nil }
}

enum InlineTextBuilder {
    /// Builds the composable inline text.
    ///
    /// - Parameter baseFontSize: the current body point size after Dynamic Type
    ///   scaling; inline formula images are typeset at this size and offset so
    ///   they sit on the text baseline.
    static func make(
        _ spans: [MarkdownInlineSpan],
        theme: StreamMarkdownTheme,
        configuration: StreamMarkdownConfiguration,
        baseFontSize: CGFloat
    ) -> StreamMarkdownInlineText {
        var text = Text(verbatim: "")
        var accessible = ""
        var containsMath = false
        var lastCharacter: Character?

        for (index, span) in spans.enumerated() {
            switch span.kind {
            case .text(let value):
                text = text + styled(spanText(value, span: span, theme: theme, inlineCode: false), style: span.style)
                accessible += value
                lastCharacter = value.last ?? lastCharacter
            case .softBreak:
                // A soft break reflows like a space, except between CJK
                // characters where the line break itself is the separator.
                let next = firstCharacter(after: index, in: spans)
                if !(isCJK(lastCharacter) && isCJK(next)) {
                    text = text + Text(verbatim: " ")
                    accessible += " "
                    lastCharacter = " "
                }
            case .hardBreak:
                text = text + Text(verbatim: "\n")
                accessible += "\n"
                lastCharacter = "\n"
            case .code(let value):
                text = text + styled(spanText(value, span: span, theme: theme, inlineCode: true), style: span.style)
                accessible += value
                lastCharacter = value.last ?? lastCharacter
            case .math(let latex):
                containsMath = true
                accessible += latex
                text = text + math(latex, span: span, theme: theme, configuration: configuration, baseFontSize: baseFontSize)
                lastCharacter = latex.last ?? lastCharacter
            case .image(let alt, _):
                // Remote images are never fetched; the alt text is the whole
                // rendering contract for an image span.
                let altText = alt.isEmpty ? configuration.copy.image : alt
                text = text + styled(Text(verbatim: altText).font(theme.imagePlaceholderFont), style: span.style)
                accessible += altText
                lastCharacter = altText.last ?? lastCharacter
            case .footnoteRef(let label):
                text = text + Text(verbatim: "[\(label)]")
                    .font(theme.captionFont)
                    .baselineOffset(3)
                accessible += label
                lastCharacter = label.last ?? lastCharacter
            }
        }
        return StreamMarkdownInlineText(
            text: text,
            accessibilityText: containsMath ? accessible : nil
        )
    }

    /// Plain-text projection used for accessibility labels, tests and table
    /// cells: formulas are spelled as raw LaTeX and images as their alt text.
    static func plainText(_ spans: [MarkdownInlineSpan], configuration: StreamMarkdownConfiguration) -> String {
        var result = ""
        for span in spans {
            switch span.kind {
            case .text(let value): result += value
            case .softBreak: result += " "
            case .hardBreak: result += "\n"
            case .code(let value): result += value
            case .math(let latex): result += latex
            case .image(let alt, _): result += alt.isEmpty ? configuration.copy.image : alt
            case .footnoteRef(let label): result += label
            }
        }
        return result
    }

    private static func math(
        _ latex: String,
        span: MarkdownInlineSpan,
        theme: StreamMarkdownTheme,
        configuration: StreamMarkdownConfiguration,
        baseFontSize: CGFloat
    ) -> Text {
        if !latex.isEmpty,
           let renderer = configuration.mathRenderer,
           let image = renderer.inlineImage(for: latex, fontSize: baseFontSize) {
            // `Text(Image)` aligns the image bottom with the text baseline; the
            // image's own descent is compensated so the formula baseline lands
            // on the surrounding baseline (the same heuristic every inline
            // math renderer uses, since the raster has no font metrics).
            let descent = image.size.height * 0.22
            return Text(Image(uiImage: image)).baselineOffset(-descent)
        }
        return styled(
            Text(verbatim: latex.isEmpty ? " " : latex).font(theme.inlineMathFallbackFont),
            style: span.style
        )
    }

    /// Builds one styled run. A link becomes interactive only when the IR marks
    /// it allowed, which is the Rust-side scheme allow-list; every other span
    /// stays plain text that cannot open a URL.
    private static func spanText(
        _ value: String,
        span: MarkdownInlineSpan,
        theme: StreamMarkdownTheme,
        inlineCode: Bool
    ) -> Text {
        let url = span.link.flatMap { link in
            link.allowed ? URL(string: link.url) : nil
        }
        guard inlineCode || url != nil else { return Text(verbatim: value) }
        var attributed = AttributedString(value)
        if inlineCode {
            attributed.font = theme.inlineCodeFont
            attributed.foregroundColor = theme.label
            attributed.backgroundColor = theme.inlineCodeBackground
        }
        if let url {
            attributed.link = url
            if !inlineCode { attributed.foregroundColor = theme.linkColor }
        }
        return Text(attributed)
    }

    private static func styled(_ text: Text, style: MarkdownInlineStyle) -> Text {
        var result = text
        if style.bold { result = result.bold() }
        if style.italic { result = result.italic() }
        if style.strikethrough { result = result.strikethrough() }
        return result
    }

    private static func firstCharacter(after index: Int, in spans: [MarkdownInlineSpan]) -> Character? {
        guard index + 1 < spans.count else { return nil }
        switch spans[index + 1].kind {
        case .text(let value): return value.first
        case .code(let value): return value.first
        case .math(let latex): return latex.first
        case .image(let alt, _): return alt.first
        case .footnoteRef(let label): return label.first
        case .softBreak, .hardBreak: return nil
        }
    }

    private static func isCJK(_ character: Character?) -> Bool {
        guard let scalar = character?.unicodeScalars.first else { return false }
        switch scalar.value {
        case 0x3000...0x303F, 0x3040...0x30FF, 0x3400...0x4DBF, 0x4E00...0x9FFF,
             0xF900...0xFAFF, 0xFF00...0xFFEF, 0x20000...0x2FA1F:
            return true
        default:
            return false
        }
    }
}

/// Renders one paragraph/heading body. When the content contains formulas the
/// whole run gets an accessibility label that spells them as raw LaTeX, so
/// VoiceOver never announces an unnamed image.
struct StreamMarkdownInlineTextView: View {
    let inlines: [MarkdownInlineSpan]
    let context: StreamMarkdownRenderContext
    let font: Font

    var body: some View {
        let inline = InlineTextBuilder.make(
            inlines,
            theme: context.theme,
            configuration: context.configuration,
            baseFontSize: context.bodyFontSize
        )
        Group {
            if let accessible = inline.accessibilityText {
                inline.text
                    .font(font)
                    .accessibilityLabel(Text(verbatim: accessible))
            } else {
                inline.text.font(font)
            }
        }
        .fixedSize(horizontal: false, vertical: true)
    }
}
