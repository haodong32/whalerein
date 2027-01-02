// Converts the flat `[MarkdownInlineSpan]` arena into a composable `Text`.
//
// Spans are deliberately non-recursive: style flags, a link and a kind can be
// combined freely (bold link, code inside a link, bold inline formula). The
// builder also produces the accessibility string VoiceOver needs when a formula
// is rendered as an image — the requirement is to read the raw LaTeX rather
// than announce an unnamed image.

import SwiftUI
import WhaleReinMobile

/// A link that was actually attached to a rendered inline run. Only links the
/// IR marks as allowed appear here; disallowed links stay inert plain text.
struct StreamMarkdownInlineLink: Equatable {
    let text: String
    let url: URL
}

/// Rendered inline content plus its accessibility projection.
struct StreamMarkdownInlineText {
    let text: Text
    /// Non-nil only when the content contains math: the whole accessible string
    /// with formulas spelled as raw LaTeX.
    let accessibilityText: String?
    /// Interactive links applied while building `text`, in document order.
    /// Exposed so tests can verify link policy without hosting SwiftUI views.
    let links: [StreamMarkdownInlineLink]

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
        baseFontSize: CGFloat,
        colorScheme: ColorScheme = .light
    ) -> StreamMarkdownInlineText {
        var text = Text(verbatim: "")
        var accessible = ""
        var containsMath = false
        var lastCharacter: Character?
        var links: [StreamMarkdownInlineLink] = []

        for (index, span) in spans.enumerated() {
            switch span.kind {
            case .text(let value):
                let run = styledRun(value, span: span, theme: theme, inlineCode: false)
                text = text + styled(run.text, style: span.style)
                if let link = run.link { links.append(link) }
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
                let run = styledRun(value, span: span, theme: theme, inlineCode: true)
                text = text + styled(run.text, style: span.style)
                if let link = run.link { links.append(link) }
                accessible += value
                lastCharacter = value.last ?? lastCharacter
            case .math(let latex):
                containsMath = true
                accessible += latex
                let run = math(
                    latex,
                    span: span,
                    theme: theme,
                    configuration: configuration,
                    baseFontSize: baseFontSize,
                    colorScheme: colorScheme
                )
                text = text + run.text
                if let link = run.link { links.append(link) }
                lastCharacter = latex.last ?? lastCharacter
            case .image(let alt, let url):
                // Remote images are never fetched; inside a text run the alt
                // text carries a quiet photo marker so the reference reads as
                // an image instead of an unexplained italic phrase. An explicit
                // allowed outer link wins (the IR owns the scheme allow-list);
                // otherwise the image's own http(s) reference stays tappable
                // even inside lists, quotes and headings, where the block-level
                // image chip cannot apply.
                let altText = alt.isEmpty ? configuration.copy.image : alt
                let target = allowedLinkURL(for: span)
                    ?? (span.link == nil ? Self.externalImageURL(url) : nil)
                if let target {
                    var attributed = AttributedString(altText)
                    attributed.font = theme.imagePlaceholderFont
                    attributed.foregroundColor = theme.linkColor
                    attributed.link = target
                    text = text
                        + Text(Image(systemName: "photo")).font(theme.imagePlaceholderFont)
                        + Text(verbatim: " ")
                        + Text(attributed)
                    links.append(StreamMarkdownInlineLink(text: altText, url: target))
                } else {
                    text = text
                        + Text(Image(systemName: "photo")).font(theme.imagePlaceholderFont)
                        + Text(verbatim: " ")
                        + styledRun(
                            altText,
                            span: span,
                            theme: theme,
                            inlineCode: false,
                            font: theme.imagePlaceholderFont
                        ).text
                }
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
            accessibilityText: containsMath ? accessible : nil,
            links: links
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
        baseFontSize: CGFloat,
        colorScheme: ColorScheme
    ) -> (text: Text, link: StreamMarkdownInlineLink?) {
        // An image-backed `Text(Image)` cannot carry a link. When the IR
        // allows one, keep the formula interactive by falling back to the
        // linked LaTeX text instead of silently dropping the link.
        if allowedLinkURL(for: span) == nil,
           !latex.isEmpty,
           let renderer = configuration.mathRenderer,
           let formula = renderer.inlineFormula(
               for: latex,
               fontSize: baseFontSize,
               colorScheme: colorScheme
           ) {
            // `Text(Image)` aligns the image bottom with the text baseline; use
            // the typesetter's exact descent so superscripts and fractions sit
            // squarely on the surrounding baseline.
            return (Text(Image(uiImage: formula.image)).baselineOffset(-formula.descent), nil)
        }
        let run = styledRun(
            latex.isEmpty ? " " : latex,
            span: span,
            theme: theme,
            inlineCode: false,
            font: theme.inlineMathFallbackFont
        )
        return (styled(run.text, style: span.style), run.link)
    }

    /// An image reference is actionable only for http(s): a Host path or a
    /// relative reference cannot be opened by the client.
    static func externalImageURL(_ url: String) -> URL? {
        let trimmed = url.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              let parsed = URL(string: trimmed),
              let scheme = parsed.scheme?.lowercased(),
              scheme == "http" || scheme == "https"
        else { return nil }
        return parsed
    }

    private static func allowedLinkURL(for span: MarkdownInlineSpan) -> URL? {
        span.link.flatMap { link in
            link.allowed ? URL(string: link.url) : nil
        }
    }

    /// Builds one styled run. A link becomes interactive only when the IR marks
    /// it allowed, which is the Rust-side scheme allow-list; every other span
    /// stays plain text that cannot open a URL.
    private static func styledRun(
        _ value: String,
        span: MarkdownInlineSpan,
        theme: StreamMarkdownTheme,
        inlineCode: Bool,
        font: Font? = nil
    ) -> (text: Text, link: StreamMarkdownInlineLink?) {
        let url = allowedLinkURL(for: span)
        guard inlineCode || url != nil || font != nil else {
            return (Text(verbatim: value), nil)
        }
        var attributed = AttributedString(value)
        if inlineCode {
            attributed.font = font ?? theme.inlineCodeFont
            attributed.foregroundColor = theme.label
        } else if let font {
            attributed.font = font
        }
        if let url {
            attributed.link = url
            if !inlineCode { attributed.foregroundColor = theme.linkColor }
        }
        let link = url.map { StreamMarkdownInlineLink(text: value, url: $0) }
        let text = inlineCode
            ? Text(attributed).customAttribute(InlineCodeTextAttribute())
            : Text(attributed)
        return (text, link)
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
            baseFontSize: context.bodyFontSize,
            colorScheme: context.colorScheme
        )
        Group {
            if let accessible = inline.accessibilityText {
                inline.text
                    .font(font)
                    .textRenderer(InlineCodeTextRenderer(background: context.theme.inlineCodeBackground))
                    .accessibilityLabel(Text(verbatim: accessible))
            } else {
                inline.text
                    .font(font)
                    .textRenderer(InlineCodeTextRenderer(background: context.theme.inlineCodeBackground))
            }
        }
        .fixedSize(horizontal: false, vertical: true)
    }
}

struct InlineCodeTextAttribute: TextAttribute {}

struct InlineCodeTextRenderer: TextRenderer {
    let background: Color
    var cornerRadius: CGFloat = 5

    func draw(layout: Text.Layout, in ctx: inout GraphicsContext) {
        for line in layout {
            var pendingRect: CGRect?
            for run in line {
                if run[InlineCodeTextAttribute.self] != nil {
                    let rect = run.typographicBounds.rect
                    pendingRect = pendingRect.map { $0.union(rect) } ?? rect
                } else {
                    flushPill(&pendingRect, in: &ctx)
                }
            }
            flushPill(&pendingRect, in: &ctx)
            for run in line {
                ctx.draw(run)
            }
        }
    }

    private func flushPill(_ rect: inout CGRect?, in ctx: inout GraphicsContext) {
        guard let union = rect else { return }
        let pillRect = union.insetBy(dx: -4, dy: -0.5)
        let path = RoundedRectangle(cornerRadius: cornerRadius, style: .continuous).path(in: pillRect)
        ctx.fill(path, with: .color(background))
        rect = nil
    }
}
