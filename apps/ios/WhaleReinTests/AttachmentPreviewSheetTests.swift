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
}
