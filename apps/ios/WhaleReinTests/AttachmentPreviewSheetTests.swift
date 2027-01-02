// Regression tests for the off-main, once-per-URL attachment preview loader.

import Foundation
import SwiftUI
import Testing
import UIKit
@testable import WhaleRein

private actor PreviewLoadCounter {
    private(set) var count = 0

    func increment() {
        count += 1
    }
}

@Suite("Attachment preview model")
@MainActor
struct AttachmentPreviewSheetTests {
    private func temporaryURL() -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("AttachmentPreviewSheetTests-\(UUID().uuidString)")
    }

    private func appSource(_ relativePath: String) throws -> String {
        var directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        for _ in 0..<4 {
            let candidate = directory.appendingPathComponent("WhaleRein", isDirectory: true)
            if FileManager.default.fileExists(atPath: candidate.path) {
                return try String(
                    contentsOf: candidate.appendingPathComponent(relativePath),
                    encoding: .utf8
                )
            }
            directory.deleteLastPathComponent()
        }
        Issue.record("app source root not found from #filePath")
        return ""
    }

    @Test("the loader runs once per URL and stores decoded text")
    func loaderRunsOncePerURL() async throws {
        let url = temporaryURL()
        let secondURL = temporaryURL()
        defer {
            try? FileManager.default.removeItem(at: url)
            try? FileManager.default.removeItem(at: secondURL)
        }
        try Data("hello".utf8).write(to: url)
        try Data("second".utf8).write(to: secondURL)

        let counter = PreviewLoadCounter()
        let model = AttachmentPreviewModel { url in
            await counter.increment()
            return await AttachmentPreviewTextLoader.loadOffMain(from: url)
        }

        await model.load(url: url)
        await model.load(url: url)
        #expect(await counter.count == 1)
        #expect(model.content == .text("hello"))

        await model.load(url: secondURL)
        #expect(await counter.count == 2)
        #expect(model.content == .text("second"))
    }

    @Test("files above the byte bound report tooLarge without decoding")
    func oversizedFileIsTooLarge() throws {
        let url = temporaryURL()
        defer { try? FileManager.default.removeItem(at: url) }
        try Data(count: AttachmentPreviewTextLoader.maxBytes + 1).write(to: url)

        #expect(AttachmentPreviewTextLoader.load(from: url) == .tooLarge)
        #expect(AttachmentPreviewTextLoader.load(from: url, maxBytes: 8) == .tooLarge)
    }

    @Test("preview toolbar Share and Copy expose explicit accessible labels and copy state")
    func previewToolbarAccessibilityWiring() throws {
        let source = try appSource("Views/AttachmentPreviewSheet.swift")
        let lines = source
            .split(separator: "\n", omittingEmptySubsequences: false)
            .map { $0.trimmingCharacters(in: .whitespaces) }
        func containsWire(_ sequence: [String]) -> Bool {
            guard sequence.count <= lines.count else { return false }
            return (0...(lines.count - sequence.count)).contains { start in
                Array(lines[start..<(start + sequence.count)]) == sequence
            }
        }
        // The accessible label, value and identifier must be wired in one
        // modifier chain on each toolbar action; loose substring checks could
        // pass while the modifiers drifted to another button.
        #expect(containsWire([
            ".accessibilityLabel(Text(L10nKey.conversationAttachmentShare.key))",
            ".accessibilityIdentifier(\"attachment.preview.share\")",
        ]))
        #expect(containsWire([
            ".accessibilityLabel(Text(L10nKey.conversationAttachmentCopy.key))",
            ".accessibilityValue(Text(copyFeedback.isCopied ? L10nKey.commonCopied.key : \"\"))",
            ".accessibilityIdentifier(\"attachment.preview.copy\")",
        ]))
    }

    @Test("BUG-76: AttachmentPreviewSheet highlights code from filename extension when URL is a content-addressed cache key")
    func bug76_previewSheetHighlightsCodeFromNameNotCacheURL() async throws {
        let code = """
        struct PreviewFixture {
            let name: String = "parser.swift"
        }
        """
        let sheet = AttachmentPreviewSheet(
            url: URL(fileURLWithPath: "/cache/a1b2c3d4e5f6"),
            name: "parser.swift",
            mediaType: "text/plain",
            isMarkdown: false,
            loader: { _ in .text(code) }
        )
        let window = UIWindow(frame: CGRect(x: 0, y: 0, width: 390, height: 420))
        let host = UIHostingController(rootView: sheet)
        window.rootViewController = host
        window.makeKeyAndVisible()
        host.view.frame = window.bounds
        host.view.layoutIfNeeded()
        // Let `.task(id: url)` load the text and SwiftUI re-render.
        try? await Task.sleep(for: .milliseconds(150))
        host.view.setNeedsLayout()
        host.view.layoutIfNeeded()

        let image = UIGraphicsImageRenderer(size: host.view.bounds.size).image { _ in
            host.view.drawHierarchy(in: host.view.bounds, afterScreenUpdates: true)
        }
        let cgImage = try #require(image.cgImage)
        let width = cgImage.width
        let height = cgImage.height
        var pixels = [UInt8](repeating: 0, count: width * height * 4)
        let context = try #require(CGContext(
            data: &pixels,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: width * 4,
            space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ))
        context.draw(cgImage, in: CGRect(x: 0, y: 0, width: width, height: height))

        // Sample the code body region (below the navigation bar) for non-grayscale syntax-highlight pixels.
        var coloredPixels = 0
        let startY = height / 4
        for y in startY..<height {
            for x in 0..<width {
                let offset = (y * width + x) * 4
                let r = Int(pixels[offset])
                let g = Int(pixels[offset + 1])
                let b = Int(pixels[offset + 2])
                let chroma = max(r, max(g, b)) - min(r, min(g, b))
                if chroma > 25 {
                    coloredPixels += 1
                }
            }
        }
        #expect(
            coloredPixels > 10,
            "Swift code previewed from a content-addressed cache URL must render syntax highlight colors, not monochrome"
        )
    }

    @Test("BUG-76: resolvedLanguage prefers filename extension, then URL extension, then mediaType")
    func bug76_resolvedLanguagePrecedenceAndFallback() {
        let cacheURL = URL(fileURLWithPath: "/cache/a1b2c3")
        #expect(
            AttachmentPreviewSheet.resolvedLanguage(name: "main.swift", url: cacheURL, mediaType: "text/plain")
                == "swift"
        )
        #expect(
            AttachmentPreviewSheet.resolvedLanguage(
                name: "Makefile",
                url: URL(fileURLWithPath: "/tmp/script.py"),
                mediaType: "text/plain"
            ) == "py"
        )
        #expect(
            AttachmentPreviewSheet.resolvedLanguage(name: "README", url: cacheURL, mediaType: "text/plain")
                == "text/plain"
        )
        #expect(
            AttachmentPreviewSheet.resolvedLanguage(name: "", url: cacheURL, mediaType: "") == nil
        )
        let spans = StreamMarkdownEngine.highlight("let x = 1", language: "swift")
        #expect(!spans.isEmpty)
    }
}
