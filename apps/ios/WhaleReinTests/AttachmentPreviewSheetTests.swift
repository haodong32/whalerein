// Regression tests for the off-main, once-per-URL attachment preview loader.

import Foundation
import Testing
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
}
