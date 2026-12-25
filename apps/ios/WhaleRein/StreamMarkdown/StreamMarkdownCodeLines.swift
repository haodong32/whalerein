// Code line model shared by the code block and its full-screen reader.
//
// The Rust IR hands out UTF-8 byte offsets into the whole code string; the
// per-line rows used by soft-wrap and diff modes need offsets relative to each
// line, so this builder slices the code once and rebases the spans. Diff tints
// come from the IR spans with a leading-character fallback for hand-written
// fixtures that never went through a highlighter.

import SwiftUI
import WhaleReinMobile

/// Per-block code wrap mode.
///
/// Seeded once from the host configuration and toggled locally afterwards: a
/// block never writes back to the shared configuration, so switching one block
/// to scrolling cannot change the default for the next one.
struct StreamMarkdownCodeWrap: Equatable {
    private(set) var isWrapped: Bool

    init(configuration: StreamMarkdownConfiguration) {
        isWrapped = configuration.defaultWrapCodeLines
    }

    mutating func toggle() {
        isWrapped.toggle()
    }

    /// Applies an updated host default (for example when the user toggles the
    /// Settings preference while a transcript cell is already mounted).
    mutating func syncDefault(_ defaultWrap: Bool) {
        isWrapped = defaultWrap
    }
}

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

    private final class CachedLayout: NSObject {
        let layout: StreamMarkdownCodeLineLayout
        init(_ layout: StreamMarkdownCodeLineLayout) { self.layout = layout }
    }

    private static let cache: NSCache<NSString, CachedLayout> = {
        let cache = NSCache<NSString, CachedLayout>()
        cache.countLimit = 128
        return cache
    }()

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

    static func cached(
        content: String,
        spans: [MarkdownHighlightSpan],
        isDiff: Bool,
        addTint: Color,
        deleteTint: Color,
        hunkTint: Color,
        digitWidth: CGFloat = defaultDigitWidth
    ) -> StreamMarkdownCodeLineLayout {
        // Diff tints depend on theme colors; skip the cache and avoid key allocation.
        if isDiff {
            return make(
                content: content,
                spans: spans,
                isDiff: true,
                addTint: addTint,
                deleteTint: deleteTint,
                hunkTint: hunkTint,
                digitWidth: digitWidth
            )
        }
        let key = cacheKey(
            content: content,
            spans: spans,
            digitWidth: digitWidth
        ) as NSString
        if let hit = cache.object(forKey: key) {
            return hit.layout
        }
        let built = make(
            content: content,
            spans: spans,
            isDiff: false,
            addTint: addTint,
            deleteTint: deleteTint,
            hunkTint: hunkTint,
            digitWidth: digitWidth
        )
        cache.setObject(CachedLayout(built), forKey: key)
        return built
    }

    /// Cache key for a non-diff layout. The rendered rows contain the rebased
    /// highlight spans, so two runs with the same text and span count but
    /// different offsets or kinds (for example Swift and Go highlighting of
    /// the same identifier) must not share an entry.
    static func cacheKey(
        content: String,
        spans: [MarkdownHighlightSpan],
        digitWidth: CGFloat
    ) -> String {
        var key = "v2|\(digitWidth)|\(spans.count)\u{1F}\(content)"
        for span in spans {
            key += "\u{1E}\(span.start):\(span.end):\(highlightKindToken(span.kind))"
        }
        return key
    }

    private static func highlightKindToken(_ kind: MarkdownHighlightKind) -> String {
        switch kind {
        case .keyword: return "keyword"
        case .type: return "type"
        case .function: return "function"
        case .method: return "method"
        case .property: return "property"
        case .variable: return "variable"
        case .parameter: return "parameter"
        case .string: return "string"
        case .escape: return "escape"
        case .number: return "number"
        case .constant: return "constant"
        case .comment: return "comment"
        case .operator: return "operator"
        case .punctuation: return "punctuation"
        case .attribute: return "attribute"
        case .tag: return "tag"
        case .diffAdd: return "diffAdd"
        case .diffDelete: return "diffDelete"
        case .diffHunk: return "diffHunk"
        }
    }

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
        let orderedSpans: [MarkdownHighlightSpan] = {
            guard spans.count > 1 else { return spans }
            var isSorted = true
            for index in 1..<spans.count where spans[index].start < spans[index - 1].start {
                isSorted = false
                break
            }
            return isSorted ? spans : spans.sorted { $0.start < $1.start }
        }()
        var result: [StreamMarkdownCodeLine] = []
        result.reserveCapacity(segments.count)
        var byteOffset = 0
        var spanCursor = 0
        for (index, segment) in segments.enumerated() {
            if index == segments.count - 1, segment.isEmpty, content.hasSuffix("\n") { break }
            let lineStart = byteOffset
            let lineEnd = lineStart + segment.utf8.count
            while spanCursor < orderedSpans.count, Int(orderedSpans[spanCursor].end) <= lineStart {
                spanCursor += 1
            }
            var lineSpans: [MarkdownHighlightSpan] = []
            var scan = spanCursor
            while scan < orderedSpans.count {
                let span = orderedSpans[scan]
                if Int(span.start) >= lineEnd { break }
                let start = max(Int(span.start), lineStart)
                let end = min(Int(span.end), lineEnd)
                if end > start {
                    lineSpans.append(
                        MarkdownHighlightSpan(
                            start: UInt32(start - lineStart),
                            end: UInt32(end - lineStart),
                            kind: span.kind
                        )
                    )
                }
                scan += 1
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
