// Visual tokens for StreamMarkdown.
//
// This file deliberately knows nothing about WhaleRein: it maps the Rust IR's
// semantic highlight kinds and block roles onto fonts, colours and spacing so
// the component can be extracted into a standalone package unchanged. Every
// colour is defined for light and dark appearance and follows the system
// semantic colours where they exist.

import SwiftUI
import WhaleReinMobile

/// The 19 semantic syntax slots produced by the Rust highlighter.
///
/// The order is frozen by `MarkdownHighlightKind`; hosts can replace the whole
/// palette through `StreamMarkdownTheme.syntax`.
struct StreamMarkdownSyntaxColors {
    var keyword: Color
    var type: Color
    var function: Color
    var method: Color
    var property: Color
    var variable: Color
    var parameter: Color
    var string: Color
    var escape: Color
    var number: Color
    var constant: Color
    var comment: Color
    var `operator`: Color
    var punctuation: Color
    var attribute: Color
    var tag: Color
    var diffAdd: Color
    var diffDelete: Color
    var diffHunk: Color

    /// Xcode-like light/dark palette.
    init() {
        keyword = .streamMarkdownDynamic(0x9B2393, 0xFC5FA3)
        type = .streamMarkdownDynamic(0x0B4F79, 0x5DD8FF)
        function = .streamMarkdownDynamic(0x326D74, 0x67B7A4)
        method = .streamMarkdownDynamic(0x326D74, 0x67B7A4)
        property = .streamMarkdownDynamic(0x326D74, 0x67B7A4)
        variable = .streamMarkdownDynamic(0x0F68A0, 0x9EF1DD)
        parameter = .streamMarkdownDynamic(0x0F68A0, 0x9EF1DD)
        string = .streamMarkdownDynamic(0xC41A16, 0xFC6A5D)
        escape = .streamMarkdownDynamic(0x6C36A9, 0xD0BF69)
        number = .streamMarkdownDynamic(0x1C00CF, 0xD0BF69)
        constant = .streamMarkdownDynamic(0x1C00CF, 0xD0BF69)
        comment = .streamMarkdownDynamic(0x536579, 0x7F8C98)
        `operator` = .streamMarkdownDynamic(0x3E5D6B, 0xC7C7C7)
        punctuation = .streamMarkdownDynamic(0x3E5D6B, 0xC7C7C7)
        attribute = .streamMarkdownDynamic(0x815F03, 0xF4BF75)
        tag = .streamMarkdownDynamic(0x9B2393, 0xFC5FA3)
        diffAdd = .streamMarkdownDynamic(0x1F7A33, 0x7EE787)
        diffDelete = .streamMarkdownDynamic(0xC0392B, 0xFF7B72)
        diffHunk = .streamMarkdownDynamic(0x0B6E99, 0x79C0FF)
    }

    /// Memberwise initializer for hosts that bring their own palette (for
    /// example an editor theme). The default initializer supplies the built-in
    /// Xcode-like light/dark palette.
    init(
        keyword: Color,
        type: Color,
        function: Color,
        method: Color,
        property: Color,
        variable: Color,
        parameter: Color,
        string: Color,
        escape: Color,
        number: Color,
        constant: Color,
        comment: Color,
        operator: Color,
        punctuation: Color,
        attribute: Color,
        tag: Color,
        diffAdd: Color,
        diffDelete: Color,
        diffHunk: Color
    ) {
        self.keyword = keyword
        self.type = type
        self.function = function
        self.method = method
        self.property = property
        self.variable = variable
        self.parameter = parameter
        self.string = string
        self.escape = escape
        self.number = number
        self.constant = constant
        self.comment = comment
        self.`operator` = `operator`
        self.punctuation = punctuation
        self.attribute = attribute
        self.tag = tag
        self.diffAdd = diffAdd
        self.diffDelete = diffDelete
        self.diffHunk = diffHunk
    }

    func color(for kind: MarkdownHighlightKind) -> Color {
        switch kind {
        case .keyword: return keyword
        case .type: return type
        case .function: return function
        case .method: return method
        case .property: return property
        case .variable: return variable
        case .parameter: return parameter
        case .string: return string
        case .escape: return escape
        case .number: return number
        case .constant: return constant
        case .comment: return comment
        case .operator: return `operator`
        case .punctuation: return punctuation
        case .attribute: return attribute
        case .tag: return tag
        case .diffAdd: return diffAdd
        case .diffDelete: return diffDelete
        case .diffHunk: return diffHunk
        }
    }
}

/// Fonts, colours and metrics injected into every rendered block.
struct StreamMarkdownTheme {
    var bodyFont: Font = .body
    var calloutFont: Font = .callout
    var captionFont: Font = .caption
    var captionStrongFont: Font = .caption.weight(.semibold)
    var codeFont: Font = .system(.footnote, design: .monospaced)
    var inlineCodeFont: Font = .system(.callout, design: .monospaced)
    var inlineMathFallbackFont: Font = .system(.callout, design: .monospaced)
    var headingFonts: [Font] = [
        .title2.weight(.bold),
        .title3.weight(.bold),
        .headline,
        .subheadline.weight(.semibold),
        .subheadline.weight(.semibold),
        .subheadline.weight(.semibold),
    ]
    var blockSpacing: CGFloat = 10
    var listItemSpacing: CGFloat = 5
    var listIndent: CGFloat = 16
    var codeCornerRadius: CGFloat = 10
    var codePadding: CGFloat = 12
    var tableCornerRadius: CGFloat = 10
    var quoteBarWidth: CGFloat = 3
    var imagePlaceholderFont: Font = .caption.italic()

    var label: Color = .primary
    var secondaryLabel: Color = .secondary
    var linkColor: Color = .accentColor
    var blockBackground: Color = .streamMarkdownDynamic(0xF2F3F5, 0x1E1F22)
    var border: Color = .streamMarkdownDynamic(0xD8DADE, 0x3A3B40)
    var inlineCodeBackground: Color = .streamMarkdownDynamic(0xE9EAEC, 0x2E2F34)
    var tableBackground: Color = .streamMarkdownDynamic(0xF7F8F9, 0x17181B)
    var tableHeaderBackground: Color = .streamMarkdownDynamic(0xEDEEF1, 0x232428)
    var quoteDefaultBar: Color = .streamMarkdownDynamic(0xB8BCC3, 0x56575C)
    var quoteDefaultText: Color = .secondary
    var diffAddTint: Color = .streamMarkdownDynamic(0xE6FFEC, 0x0F2A1A)
    var diffDeleteTint: Color = .streamMarkdownDynamic(0xFFEBE9, 0x2D1214)
    var diffHunkTint: Color = .streamMarkdownDynamic(0xDDF4FF, 0x08213D)
    var alertNote: Color = .streamMarkdownDynamic(0x0969DA, 0x58A6FF)
    var alertTip: Color = .streamMarkdownDynamic(0x1A7F37, 0x3FB950)
    var alertImportant: Color = .streamMarkdownDynamic(0x8250DF, 0xBC8CFF)
    var alertWarning: Color = .streamMarkdownDynamic(0x9A6700, 0xD29922)
    var alertCaution: Color = .streamMarkdownDynamic(0xCF222E, 0xF85149)

    var syntax = StreamMarkdownSyntaxColors()

    static let system = StreamMarkdownTheme()

    func font(forHeading level: UInt8) -> Font {
        guard level >= 1, level <= 6 else { return headingFonts[2] }
        return headingFonts[Int(level) - 1]
    }

    /// Applies the semantic highlighter spans to a code string. The spans are
    /// UTF-8 byte offsets into `code`; a span that does not land on a character
    /// boundary is ignored instead of crashing on malformed input.
    ///
    /// Uses a monotonic UTF-8 cursor so sorted spans from Rust run in O(N)
    /// instead of re-scanning from `startIndex` on every token.
    func highlightedCode(_ code: String, spans: [MarkdownHighlightSpan]) -> AttributedString {
        var attributed = AttributedString(code)
        attributed.font = codeFont
        attributed.foregroundColor = label
        guard !spans.isEmpty else { return attributed }

        let utf8 = code.utf8
        let totalBytes = utf8.count
        var cursorOffset = 0
        var cursorIndex = utf8.startIndex

        func advance(to targetOffset: Int) -> String.Index? {
            guard targetOffset >= 0, targetOffset <= totalBytes else { return nil }
            if targetOffset < cursorOffset {
                cursorOffset = 0
                cursorIndex = utf8.startIndex
            }
            if targetOffset > cursorOffset {
                cursorIndex = utf8.index(cursorIndex, offsetBy: targetOffset - cursorOffset)
                cursorOffset = targetOffset
            }
            return cursorIndex.samePosition(in: code)
        }

        for span in spans {
            let start = Int(span.start)
            let end = Int(span.end)
            guard start < end,
                  let lower = advance(to: start),
                  let upper = advance(to: end),
                  let attributedLower = AttributedString.Index(lower, within: attributed),
                  let attributedUpper = AttributedString.Index(upper, within: attributed)
            else { continue }
            attributed[attributedLower..<attributedUpper].foregroundColor =
                syntax.color(for: span.kind)
        }
        return attributed
    }
}

extension Color {
    /// Builds a colour that resolves per appearance. Falls back to the light
    /// value on platforms without UIKit (the component targets iOS/Catalyst).
    static func streamMarkdownDynamic(_ light: UInt32, _ dark: UInt32) -> Color {
        #if canImport(UIKit)
        return Color(uiColor: UIColor { traits in
            traits.userInterfaceStyle == .dark
                ? UIColor(streamMarkdownHex: dark)
                : UIColor(streamMarkdownHex: light)
        })
        #else
        return Color(streamMarkdownHex: light)
        #endif
    }

    init(streamMarkdownHex value: UInt32) {
        self.init(
            red: Double((value >> 16) & 0xFF) / 255.0,
            green: Double((value >> 8) & 0xFF) / 255.0,
            blue: Double(value & 0xFF) / 255.0
        )
    }
}

#if canImport(UIKit)
extension UIColor {
    convenience init(streamMarkdownHex value: UInt32) {
        self.init(
            red: CGFloat((value >> 16) & 0xFF) / 255.0,
            green: CGFloat((value >> 8) & 0xFF) / 255.0,
            blue: CGFloat(value & 0xFF) / 255.0,
            alpha: 1
        )
    }
}
#endif

extension String {
    /// Converts a UTF-8 byte offset into a `String.Index`, tolerating offsets
    /// that fall inside a multi-byte scalar by returning nil.
    func streamMarkdownIndex(utf8Offset: Int) -> String.Index? {
        guard utf8Offset >= 0, utf8Offset <= utf8.count else { return nil }
        let index = utf8.index(startIndex, offsetBy: utf8Offset)
        return index.samePosition(in: self)
    }
}
