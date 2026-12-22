// Arena resolution for the flat Rust block IR: nested child blocks, cycle and
// depth guards, document-order ordinals for accessibility identifiers and the
// streaming guarantee that appending to the tail never renumbers prior blocks.

import Foundation
import SwiftUI
import Testing
import UIKit
import WhaleReinMobile
@testable import WhaleRein

@Suite("StreamMarkdown blocks")
struct StreamMarkdownBlockTests {
    private func parse(_ text: String, streaming: Bool = false) -> MarkdownDocument {
        var options = defaultMarkdownParseOptions()
        options.streaming = streaming
        return StreamMarkdownEngine.parse(text, options: options)
    }

    private func context(
        _ document: MarkdownDocument,
        configuration: StreamMarkdownConfiguration = StreamMarkdownConfiguration()
    ) -> StreamMarkdownRenderContext {
        StreamMarkdownRenderContext(
            document: document,
            theme: .system,
            configuration: configuration,
            bodyFontSize: 17
        )
    }

    @Test("a nested list resolves its child block ids inside the arena")
    func nestedListResolution() {
        let document = parse("- first\n  - nested\n- second")
        let rendered = context(document)
        let roots = StreamMarkdownBlockResolver.resolve(
            ids: rendered.arena.rootIds,
            arena: rendered.arena,
            depth: 0,
            visited: [],
            depthLimit: rendered.configuration.renderDepthLimit
        )
        #expect(roots.count == 1)
        guard case .listBlock(_, _, let items)? = roots.first?.block.kind else {
            Issue.record("expected a list block")
            return
        }
        let childIDs = items.flatMap(\.childBlockIds)
        #expect(!childIDs.isEmpty)
        #expect(childIDs.allSatisfy { rendered.arena.block($0) != nil })
    }

    @Test("deeply nested quotes are guarded by the render depth limit")
    func deepNestingGuard() {
        // The Rust parser already flattens beyond `max_nesting_depth`; the
        // renderer's own depth limit is a second, independent guard so SwiftUI
        // cannot be driven into unbounded recursion.
        let document = parse(String(repeating: "> ", count: 300) + "deep")
        let rendered = context(document)
        var depth = 0
        var ids = rendered.arena.rootIds
        var visited: Set<UInt32> = []
        var levels = 0
        while depth < 500 {
            let resolved = StreamMarkdownBlockResolver.resolve(
                ids: ids,
                arena: rendered.arena,
                depth: depth,
                visited: visited,
                depthLimit: rendered.configuration.renderDepthLimit
            )
            if resolved.isEmpty {
                #expect(depth <= rendered.configuration.renderDepthLimit)
                break
            }
            levels += 1
            guard let first = resolved.first else { break }
            visited.insert(first.arenaId)
            if case .quote(_, let children) = first.block.kind {
                ids = children
            } else {
                break
            }
            depth += 1
        }
        #expect(levels <= rendered.configuration.renderDepthLimit)
    }

    @Test("visited ids and out-of-bounds ids are dropped")
    func resolverGuards() {
        let document = parse("A paragraph.\n\nAnother paragraph.")
        let rendered = context(document)
        let first = rendered.arena.rootIds.first ?? 0
        #expect(StreamMarkdownBlockResolver.resolve(
            ids: [first],
            arena: rendered.arena,
            depth: 0,
            visited: [first],
            depthLimit: 32
        ).isEmpty)
        #expect(StreamMarkdownBlockResolver.resolve(
            ids: [UInt32.max],
            arena: rendered.arena,
            depth: 0,
            visited: [],
            depthLimit: 32
        ).isEmpty)
        #expect(rendered.arena.block(UInt32.max) == nil)
        #expect(StreamMarkdownBlockResolver.resolve(
            ids: [first],
            arena: rendered.arena,
            depth: 32,
            visited: [],
            depthLimit: 32
        ).isEmpty)
    }

    @Test("every block has a unique stable id, even for repeated content")
    func stableIDsAreUnique() {
        let document = parse("""
        ---

        ---

        same paragraph

        same paragraph

        ---
        """)
        let ids = document.blocks.map(\.stableId)
        #expect(ids.count == Set(ids).count)
    }

    @Test("appending a tail keeps the stable ids of earlier blocks")
    func stableIDsUnderStreamingAppend() {
        let prefix = "## Title\n\nFirst paragraph.\n\n```swift\nlet value = 1\n```"
        let full = prefix + "\n\nA new trailing paragraph."
        let prefixDocument = parse(prefix)
        let fullDocument = parse(full)
        let prefixIDs = prefixDocument.rootIds.compactMap { prefixDocument.blocks.indices.contains(Int($0)) ? prefixDocument.blocks[Int($0)].stableId : nil }
        let fullIDs = fullDocument.rootIds.compactMap { fullDocument.blocks.indices.contains(Int($0)) ? fullDocument.blocks[Int($0)].stableId : nil }
        #expect(prefixIDs.count >= 2)
        #expect(Array(fullIDs.prefix(prefixIDs.count)) == prefixIDs)
    }

    @Test("code and table ordinals follow document order across nesting")
    func documentOrderOrdinals() {
        let document = parse("""
        ```swift
        let first = 1
        ```

        > quoted text
        >
        > ```swift
        > let second = 2
        > ```

        | A | B |
        | --- | --- |
        | 1 | 2 |

        ```swift
        let third = 3
        ```
        """)
        let rendered = context(document)
        var codes: [Int] = []
        var tables: [Int] = []
        for block in document.blocks {
            switch block.kind {
            case .code:
                codes.append(rendered.codeOrdinal(for: block.stableId))
            case .table:
                tables.append(rendered.tableOrdinal(for: block.stableId))
            default:
                break
            }
        }
        #expect(codes.sorted() == [1, 2, 3])
        #expect(tables.sorted() == [1])
    }

    @Test("configuration defaults match the component contract")
    func configurationDefaults() {
        let configuration = StreamMarkdownConfiguration()
        #expect(configuration.foldCodeLineThreshold == 25)
        #expect(configuration.foldTableRowThreshold == 30)
        #expect(configuration.showLineNumbers)
        #expect(configuration.mathRenderer == nil)
        #expect(configuration.customCodeBlockView == nil)
        #expect(configuration.fallbackHighlighter == nil)
        #expect(configuration.parseOptions.streaming == false)
        #expect(configuration.options(streaming: true).streaming)
        #expect(configuration.options(streaming: true).enableHighlight == configuration.parseOptions.enableHighlight)
    }

    @Test("the host identifier closure receives document-order ordinals")
    func identifierInjection() {
        var configuration = StreamMarkdownConfiguration()
        configuration.accessibilityIdentifier = { role, ordinal in
            switch role {
            case .codeHeader: return "code.header.test-\(ordinal)"
            case .codeCopy: return "code.copy.test-\(ordinal)"
            case .codeCopied: return "code.copied"
            case .table: return "markdown.table.test-\(ordinal)"
            }
        }
        #expect(configuration.identifier(.codeHeader, 1) == "code.header.test-1")
        #expect(configuration.identifier(.codeCopy, 2) == "code.copy.test-2")
        #expect(configuration.identifier(.codeCopied, 1) == "code.copied")
        #expect(configuration.identifier(.table, 1) == "markdown.table.test-1")
        #expect(StreamMarkdownConfiguration().identifier(.table, 1) == nil)
    }

    @Test("a malformed document with a self-referencing quote renders nothing extra")
    func cycleGuard() {
        // Hand-built arena: quoted block points at itself through its children.
        let block = MarkdownBlock(
            stableId: 1,
            kind: .quote(alert: nil, childBlockIds: [0])
        )
        let document = MarkdownDocument(blocks: [block], rootIds: [0])
        let rendered = context(document)
        let resolved = StreamMarkdownBlockResolver.resolve(
            ids: rendered.arena.rootIds,
            arena: rendered.arena,
            depth: 0,
            visited: [],
            depthLimit: 32
        )
        #expect(resolved.count == 1)
        let next = StreamMarkdownBlockResolver.resolve(
            ids: [0],
            arena: rendered.arena,
            depth: 1,
            visited: [0],
            depthLimit: 32
        )
        #expect(next.isEmpty)
    }

    @MainActor
    @Test("rendered showcase never exceeds its proposed width")
    func showcaseRespectsProposedWidth() {
        let document = StreamMarkdownEngine.parse(
            StreamMarkdownShowcaseSample.full,
            options: StreamMarkdownConfiguration().options(streaming: false)
        )
        let config = StreamMarkdownShowcaseView.configuration
        let maxWidth: CGFloat = 393
        var offenders: [String] = []
        for rootId in document.rootIds {
            let subDoc = MarkdownDocument(blocks: document.blocks, rootIds: [rootId])
            let view = MarkdownArenaView(
                document: subDoc,
                theme: .system,
                configuration: config,
                bodyFontSize: 17
            )
            let controller = UIHostingController(rootView: view)
            let fitted = controller.sizeThatFits(in: CGSize(width: maxWidth, height: .greatestFiniteMagnitude))
            if fitted.width > maxWidth + 1 {
                offenders.append("rootId=\(rootId) width=\(Int(fitted.width)) kind=\(document.blocks[Int(rootId)].kind)")
            }
        }
        #expect(offenders.isEmpty, "blocks exceeded \(Int(maxWidth))pt: \(offenders.joined(separator: "; "))")
    }

    /// Rasterizes a rendered SwiftUI view and counts pixels close to pure red.
    @MainActor
    private func redPixelCount(in image: UIImage) -> Int {
        guard let cgImage = image.cgImage else { return 0 }
        let width = cgImage.width
        let height = cgImage.height
        var pixels = [UInt8](repeating: 0, count: width * height * 4)
        let colorSpace = CGColorSpaceCreateDeviceRGB()
        guard let context = CGContext(
            data: &pixels,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: width * 4,
            space: colorSpace,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else {
            return 0
        }
        context.draw(cgImage, in: CGRect(x: 0, y: 0, width: width, height: height))
        var count = 0
        for offset in stride(from: 0, to: pixels.count, by: 4) {
            let red = Int(pixels[offset])
            let green = Int(pixels[offset + 1])
            let blue = Int(pixels[offset + 2])
            let alpha = Int(pixels[offset + 3])
            if alpha > 200, red > 180, green < 100, blue < 100 {
                count += 1
            }
        }
        return count
    }

    @MainActor
    @Test("details summary inline code draws the same pill background as body inline code")
    func detailsSummaryInlineCodeDrawsPillBackground() throws {
        let document = parse("<details><summary>Use `code` here</summary>\n\nBody\n\n</details>")
        var theme = StreamMarkdownTheme()
        // A saturated test colour makes the pill background unambiguous against
        // black text and a white page, independent of the system palette.
        theme.inlineCodeBackground = Color(red: 1, green: 0, blue: 0)
        theme.label = .black
        theme.secondaryLabel = .black

        let view = StreamMarkdownView(document: document, theme: theme)
            .frame(width: 320, height: 120)
            .background(Color.white)
            .environment(\.colorScheme, .light)
        let renderer = ImageRenderer(content: view)
        renderer.scale = 2
        renderer.isOpaque = true
        let image = try #require(renderer.uiImage, "ImageRenderer produced no image")

        let pixels = redPixelCount(in: image)
        #expect(
            pixels > 100,
            "summary inline code must paint its pill background; found \(pixels) red pixels"
        )
    }
}
