// Arena resolution model for the flat Rust block IR.
//
// The parser emits `blocks` plus `root_ids`; containers reference their children
// by arena index. This file owns the bounds-checked arena view and the
// per-document render context (visual tokens plus the document-order ordinals
// the host maps onto accessibility identifiers).

import SwiftUI
import WhaleReinMobile

/// Bounds-checked view over the flat block arena.
struct StreamMarkdownArena {
    let blocks: [MarkdownBlock]
    let rootIds: [UInt32]

    init(document: MarkdownDocument) {
        self.blocks = document.blocks
        self.rootIds = document.rootIds
    }

    func block(_ id: UInt32) -> MarkdownBlock? {
        let index = Int(id)
        guard blocks.indices.contains(index) else { return nil }
        return blocks[index]
    }
}

/// Per-document rendering context: arena, visual tokens and the document-order
/// ordinals the host maps onto accessibility identifiers.
struct StreamMarkdownRenderContext {
    let arena: StreamMarkdownArena
    let theme: StreamMarkdownTheme
    let configuration: StreamMarkdownConfiguration
    let bodyFontSize: CGFloat
    let colorScheme: ColorScheme
    private let codeOrdinals: [UInt64: Int]
    private let tableOrdinals: [UInt64: Int]

    init(
        document: MarkdownDocument,
        theme: StreamMarkdownTheme,
        configuration: StreamMarkdownConfiguration,
        bodyFontSize: CGFloat,
        colorScheme: ColorScheme = .light
    ) {
        let arena = StreamMarkdownArena(document: document)
        self.arena = arena
        self.theme = theme
        self.configuration = configuration
        self.bodyFontSize = bodyFontSize
        self.colorScheme = colorScheme

        var codes: [UInt64: Int] = [:]
        var tables: [UInt64: Int] = [:]
        var visited: Set<UInt32> = []
        func walk(_ ids: [UInt32]) {
            for id in ids where !visited.contains(id) {
                visited.insert(id)
                guard let block = arena.block(id) else { continue }
                switch block.kind {
                case .code:
                    codes[block.stableId] = codes.count + 1
                case .table:
                    tables[block.stableId] = tables.count + 1
                case .quote(_, let children):
                    walk(children)
                case .listBlock(_, _, let items):
                    walk(items.flatMap(\.childBlockIds))
                case .details(_, let children), .footnoteDefinition(_, let children):
                    walk(children)
                default:
                    break
                }
            }
        }
        walk(arena.rootIds)
        self.codeOrdinals = codes
        self.tableOrdinals = tables
    }

    func codeOrdinal(for stableId: UInt64) -> Int { codeOrdinals[stableId] ?? 1 }

    func tableOrdinal(for stableId: UInt64) -> Int { tableOrdinals[stableId] ?? 1 }
}

/// Renders one arena level inside the transcript stack.
struct MarkdownArenaView: View {
    let context: StreamMarkdownRenderContext

    init(
        document: MarkdownDocument,
        theme: StreamMarkdownTheme,
        configuration: StreamMarkdownConfiguration,
        bodyFontSize: CGFloat,
        colorScheme: ColorScheme = .light
    ) {
        context = StreamMarkdownRenderContext(
            document: document,
            theme: theme,
            configuration: configuration,
            bodyFontSize: bodyFontSize,
            colorScheme: colorScheme
        )
    }

    var body: some View {
        VStack(alignment: .leading, spacing: context.theme.blockSpacing) {
            StreamMarkdownBlockListView(
                context: context,
                ids: context.arena.rootIds,
                depth: 0,
                visited: []
            )
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .textSelection(.enabled)
        .environment(\.openURL, openURLAction)
    }

    private var openURLAction: OpenURLAction {
        let handler = context.configuration.onOpenLink
        return OpenURLAction { url in
            guard let handler else { return .systemAction(url) }
            handler(url)
            return .handled
        }
    }
}

/// Pure resolution step for one arena level, shared by the view and its tests.
///
/// It drops out-of-bounds ids, already-visited ids and anything past the depth
/// limit, so a malformed or hostile document cannot drive unbounded recursion.
enum StreamMarkdownBlockResolver {
    struct Resolved {
        let arenaId: UInt32
        let stableId: UInt64
        let block: MarkdownBlock
    }

    static func resolve(
        ids: [UInt32],
        arena: StreamMarkdownArena,
        depth: Int,
        visited: Set<UInt32>,
        depthLimit: Int
    ) -> [Resolved] {
        guard depth < depthLimit else { return [] }
        return ids.compactMap { id in
            guard !visited.contains(id), let block = arena.block(id) else { return nil }
            return Resolved(arenaId: id, stableId: block.stableId, block: block)
        }
    }
}
