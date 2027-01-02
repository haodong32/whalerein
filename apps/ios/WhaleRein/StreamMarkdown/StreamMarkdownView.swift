// Root renderer for the arena IR.
//
// The Rust parser emits a flat block arena plus `root_ids`; containers reference
// children by index, so rendering resolves recursively behind a visited set and
// a depth limit. `ForEach` identities come from the stable Rust `stable_id`.

import SwiftUI
import WhaleReinMobile

/// `String` and `MarkdownDocument` entry points. The string entry point parses
/// off the main thread, coalescing token-rate updates to ~30 Hz while streaming
/// and skipping the throttle window for the final document.
struct StreamMarkdownView: View {
    private let text: String
    private let isStreaming: Bool
    private let documentOverride: MarkdownDocument?
    private let theme: StreamMarkdownTheme
    private let configuration: StreamMarkdownConfiguration

    @Environment(\.colorScheme) private var colorScheme
    @State private var parsed: StreamMarkdownParsedDocument?
    @State private var lastParseAt = Date.distantPast
    @ScaledMetric(relativeTo: .body) private var bodyFontSize: CGFloat = 17

    init(
        text: String,
        isStreaming: Bool = false,
        theme: StreamMarkdownTheme = .system,
        configuration: StreamMarkdownConfiguration = StreamMarkdownConfiguration()
    ) {
        self.text = text
        self.isStreaming = isStreaming
        self.documentOverride = nil
        self.theme = theme
        self.configuration = configuration
    }

    init(
        document: MarkdownDocument,
        isStreaming: Bool = false,
        theme: StreamMarkdownTheme = .system,
        configuration: StreamMarkdownConfiguration = StreamMarkdownConfiguration()
    ) {
        self.text = ""
        self.isStreaming = isStreaming
        self.documentOverride = document
        self.theme = theme
        self.configuration = configuration
    }

    /// Maximum UTF-8 byte count eligible for synchronous committed parsing
    /// (sub-millisecond in release) to eliminate 0-height first-frame flashes.
    private static let syncParseLimitBytes = 8_192

    var body: some View {
        let displayedDocument = StreamMarkdownDocumentResolver.displayedDocument(
            text: text,
            isStreaming: isStreaming,
            override: documentOverride,
            immediate: immediateDocument,
            parsed: parsed
        )
        Group {
            if let document = displayedDocument {
                MarkdownArenaView(
                    document: document,
                    theme: theme,
                    configuration: configuration,
                    bodyFontSize: bodyFontSize,
                    colorScheme: colorScheme
                )
            } else {
                Color.clear.frame(height: 0)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .task(id: StreamMarkdownParseRequest(text: text, isStreaming: isStreaming)) {
            guard documentOverride == nil else { return }
            if text.isEmpty {
                parsed = nil
                return
            }
            let request = StreamMarkdownParseRequest(text: text, isStreaming: isStreaming)
            if !isStreaming,
               StreamMarkdownEngine.cachedDocument(
                   text,
                   options: configuration.options(streaming: false)
               ) != nil {
                // `immediateDocument` already resolves this cache entry for the
                // current render, so the body shows the committed document.
                // Writing it back into `@State` would only invalidate the body
                // and re-render the same document.
                return
            }
            await parse(request)
        }
    }

    /// Committed bodies that are already cached — or small enough to parse
    /// synchronously once the Rust engine is warm — render on the very first
    /// frame without a 0-height jump.
    private var immediateDocument: MarkdownDocument? {
        guard documentOverride == nil, !text.isEmpty else { return nil }
        let options = configuration.options(streaming: isStreaming)
        if let cached = StreamMarkdownEngine.cachedDocument(text, options: options) {
            return cached
        }
        guard !isStreaming,
              StreamMarkdownEngine.isWarmedUp,
              text.utf8.count <= Self.syncParseLimitBytes
        else {
            return nil
        }
        return StreamMarkdownEngine.parse(text, options: options)
    }

    @MainActor
    private func parse(_ request: StreamMarkdownParseRequest) async {
        if request.isStreaming {
            let deadline = lastParseAt.addingTimeInterval(0.033)
            let now = Date()
            if now < deadline {
                let nanoseconds = UInt64((deadline.timeIntervalSince(now) * 1_000_000_000).rounded())
                try? await Task.sleep(nanoseconds: nanoseconds)
                guard !Task.isCancelled else { return }
            }
        }
        lastParseAt = Date()
        let options = configuration.options(streaming: request.isStreaming)
        let text = request.text
        let document = await Task.detached(priority: .userInitiated) {
            StreamMarkdownEngine.parse(text, options: options)
        }.value
        guard !Task.isCancelled else { return }
        let next = StreamMarkdownParsedDocument(request: request, document: document)
        // Do not invalidate the body for a parse the view already holds.
        if next != parsed {
            parsed = next
        }
    }
}

struct StreamMarkdownBlockListView: View {
    let context: StreamMarkdownRenderContext
    let ids: [UInt32]
    let depth: Int
    let visited: Set<UInt32>

    private struct Item: Identifiable {
        let id: UInt64
        let arenaId: UInt32
        let block: MarkdownBlock
    }

    private var items: [Item] {
        StreamMarkdownBlockResolver.resolve(
            ids: ids,
            arena: context.arena,
            depth: depth,
            visited: visited,
            depthLimit: context.configuration.renderDepthLimit
        )
        .map { Item(id: $0.stableId, arenaId: $0.arenaId, block: $0.block) }
    }

    var body: some View {
        ForEach(items) { item in
            MarkdownBlockView(
                context: context,
                block: item.block,
                arenaId: item.arenaId,
                depth: depth,
                visited: visited
            )
        }
    }
}

private struct MarkdownBlockView: View {
    let context: StreamMarkdownRenderContext
    let block: MarkdownBlock
    let arenaId: UInt32
    let depth: Int
    let visited: Set<UInt32>

    private var childVisited: Set<UInt32> { visited.union([arenaId]) }
    private var childDepth: Int { depth + 1 }

    var body: some View {
        switch block.kind {
        case .paragraph(let inlines):
            if let chips = MarkdownImageChipPresentation.chips(
                for: inlines,
                copy: context.configuration.copy
            ) {
                MarkdownImageChipRow(
                    chips: chips,
                    theme: context.theme,
                    onOpenLink: context.configuration.onOpenLink
                )
            } else {
                StreamMarkdownInlineTextView(inlines: inlines, context: context, font: context.theme.bodyFont)
            }
        case .heading(let level, let inlines):
            StreamMarkdownInlineTextView(inlines: inlines, context: context, font: context.theme.font(forHeading: level))
                .accessibilityAddTraits(.isHeader)
                .padding(.top, level <= 2 ? 6 : 2)
        case .rule:
            Divider()
                .padding(.vertical, 2)
                .accessibilityHidden(true)
        case .listBlock(let ordered, let startIndex, let items):
            StreamMarkdownListBlockView(
                ordered: ordered,
                startIndex: startIndex,
                items: items,
                context: context,
                depth: depth,
                visited: childVisited,
                childDepth: childDepth
            )
        case .quote(let alert, let childBlockIds):
            StreamMarkdownQuoteBlockView(
                alert: alert,
                childBlockIds: childBlockIds,
                context: context,
                depth: childDepth,
                visited: childVisited
            )
        case .code(let language, let content, let spans, let isClosed):
            StreamMarkdownCodeBlockView(
                language: language,
                content: content,
                spans: spans,
                isClosed: isClosed,
                context: context,
                codeOrdinal: context.codeOrdinal(for: block.stableId)
            )
        case .table(let alignments, let headers, let rows):
            StreamMarkdownTableView(
                alignments: alignments,
                headers: headers,
                rows: rows,
                context: context,
                tableOrdinal: context.tableOrdinal(for: block.stableId)
            )
        case .mathBlock(let latex, let isClosed):
            StreamMarkdownMathBlockView(latex: latex, isClosed: isClosed, context: context)
        case .details(let summary, let childBlockIds):
            StreamMarkdownDetailsBlockView(
                summary: summary,
                childBlockIds: childBlockIds,
                context: context,
                depth: childDepth,
                visited: childVisited
            )
        case .footnoteDefinition(let label, let childBlockIds):
            StreamMarkdownFootnoteBlockView(
                label: label,
                childBlockIds: childBlockIds,
                context: context,
                depth: childDepth,
                visited: childVisited
            )
        }
    }
}
