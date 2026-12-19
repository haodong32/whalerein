// Tests for the text preview's decode/missing-file contract.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Attachment preview text")
struct AttachmentPreviewTextTests {
    private func temporaryURL() -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("AttachmentPreviewTextTests-\(UUID().uuidString)")
    }

    @Test("UTF-8 text and an empty file are displayable")
    func decodableTextIsDisplayed() throws {
        let url = temporaryURL()
        defer { try? FileManager.default.removeItem(at: url) }
        try Data("hello".utf8).write(to: url)
        #expect(AttachmentPreviewTextLoader.load(from: url) == .text("hello"))

        try Data().write(to: url)
        #expect(AttachmentPreviewTextLoader.load(from: url) == .text(""))
    }

    @Test("invalid UTF-8 and a missing file report unavailable instead of empty text")
    func invalidOrMissingTextIsUnavailable() throws {
        let url = temporaryURL()
        defer { try? FileManager.default.removeItem(at: url) }
        try Data([0xFF, 0xFE, 0x00]).write(to: url)
        #expect(AttachmentPreviewTextLoader.load(from: url) == .unavailable)

        try FileManager.default.removeItem(at: url)
        #expect(AttachmentPreviewTextLoader.load(from: url) == .unavailable)
    }
}
