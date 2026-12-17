// Code line model shared by the code block and its full-screen reader.
//
// The Rust IR hands out UTF-8 byte offsets into the whole code string; the
// per-line rows used by soft-wrap and diff modes need offsets relative to each
// line, so this builder slices the code once and rebases the spans. Diff tints
// come from the IR spans with a leading-character fallback for hand-written
// fixtures that never went through a highlighter.

import SwiftUI
import WhaleReinMobile

struct StreamMarkdownCodeLine: Identifiable {
    let number: Int
    let text: String
    let spans: [MarkdownHighlightSpan]
    let tint: Color?
    var id: Int { number }
}

/// Pure layout for the code block: the per-line rows plus the single gutter
/// width every row shares. Keeping the gutter width in one value is what makes
/// the line-number column constant and right-aligned; a per-row width derived
/// from each number would drift as soon as the digit count grows.
struct StreamMarkdownCodeLineLayout {
    /// Width of one monospaced digit at the code font size.
    static let defaultDigitWidth: CGFloat = 8

    let lines: [StreamMarkdownCodeLine]
    let gutterWidth: CGFloat

    init(
        lines: [StreamMarkdownCodeLine],
        digitWidth: CGFloat = StreamMarkdownCodeLineLayout.defaultDigitWidth
    ) {
        self.lines = lines
        self.gutterWidth = CGFloat(String(max(1, lines.count)).count) * digitWidth
    }

    var rowCount: Int { lines.count }

    static func make(
        content: String,
        spans: [MarkdownHighlightSpan],
        isDiff: Bool,
        addTint: Color,
        deleteTint: Color,
        hunkTint: Color,
        digitWidth: CGFloat = defaultDigitWidth
    ) -> StreamMarkdownCodeLineLayout {
        StreamMarkdownCodeLineLayout(
            lines: StreamMarkdownCodeLineBuilder.lines(
                content: content,
                spans: spans,
                isDiff: isDiff,
                addTint: addTint,
                deleteTint: deleteTint,
                hunkTint: hunkTint
            ),
            digitWidth: digitWidth
        )
    }
}

enum StreamMarkdownCodeLineBuilder {
    static func lines(
        content: String,
        spans: [MarkdownHighlightSpan],
        isDiff: Bool,
        addTint: Color,
        deleteTint: Color,
        hunkTint: Color
    ) -> [StreamMarkdownCodeLine] {
        guard !content.isEmpty else { return [] }
        let segments = content.components(separatedBy: "\n")
        var result: [StreamMarkdownCodeLine] = []
        var byteOffset = 0
        for (index, segment) in segments.enumerated() {
            if index == segments.count - 1, segment.isEmpty, content.hasSuffix("\n") { break }
            let lineStart = byteOffset
            let lineEnd = lineStart + segment.utf8.count
            let lineSpans = spans.compactMap { span -> MarkdownHighlightSpan? in
                let start = max(Int(span.start), lineStart)
                let end = min(Int(span.end), lineEnd)
                guard end > start else { return nil }
                return MarkdownHighlightSpan(
                    start: UInt32(start - lineStart),
                    end: UInt32(end - lineStart),
                    kind: span.kind
                )
            }
            result.append(
                StreamMarkdownCodeLine(
                    number: result.count + 1,
                    text: segment,
                    spans: lineSpans,
                    tint: isDiff ? tint(for: segment, spans: lineSpans, addTint: addTint, deleteTint: deleteTint, hunkTint: hunkTint) : nil
                )
            )
            byteOffset = lineEnd + 1
        }
        return result
    }

    private static func tint(
        for line: String,
        spans: [MarkdownHighlightSpan],
        addTint: Color,
        deleteTint: Color,
        hunkTint: Color
    ) -> Color? {
        if spans.contains(where: { $0.kind == .diffHunk }) || line.hasPrefix("@@") {
            return hunkTint
        }
        if spans.contains(where: { $0.kind == .diffAdd }) || line.hasPrefix("+") {
            return addTint
        }
        if spans.contains(where: { $0.kind == .diffDelete }) || line.hasPrefix("-") {
            return deleteTint
        }
        return nil
    }
}

/// Platform clipboard primitive. Hosts can inject `onCopyCode`/`onCopyLatex`
/// instead; this keeps the component usable standalone without a business
/// dependency.
enum StreamMarkdownPasteboard {
    static func copy(_ text: String) {
        #if canImport(UIKit)
        UIPasteboard.general.string = text
        #endif
    }
}
