// Tests for the display segmentation that turns authored blocks into text,
// inline-image and gallery segments.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Message display segments")
struct MessageDisplaySegmentTests {
    private func imageBlock(
        _ id: String,
        reference: String? = nil,
        width: UInt32 = 1_200,
        height: UInt32 = 800,
        localPath: String? = nil
    ) -> TimelineBlock {
        TimelineBlock(
            blockId: id,
            streaming: false,
            payload: .attachment(
                mediaType: "image/png",
                name: "\(id).png",
                size: 4_096,
                available: true,
                reference: reference ?? "ref-\(id)",
                cacheKey: "cache-\(id)",
                width: width,
                height: height,
                localPath: localPath
            )
        )
    }

    private func textBlock(_ id: String) -> TimelineBlock {
        TimelineBlock(blockId: id, streaming: false, payload: .text(text: "text-\(id)"))
    }

    private func fileBlock(_ id: String) -> TimelineBlock {
        TimelineBlock(
            blockId: id,
            streaming: false,
            payload: .attachment(
                mediaType: "application/pdf",
                name: "\(id).pdf",
                size: 1_024,
                available: true,
                reference: "ref-\(id)",
                cacheKey: "cache-\(id)",
                width: 0,
                height: 0,
                localPath: nil
            )
        )
    }

    private func counts(_ segments: [MessageDisplaySegment]) -> [String] {
        segments.map { segment in
            switch segment {
            case .block(let block): return "block:\(block.blockId)"
            case .attachment(let block): return "attachment:\(block.blockId)"
            case .imageGallery(let payloads): return "gallery:\(payloads.count)"
            }
        }
    }

    @Test("a single image stays a plain attachment segment")
    func singleImage() {
        let segments = MessageDisplaySegments.segments(for: [imageBlock("a")])
        #expect(counts(segments) == ["attachment:a"])
        guard case .attachment(let block) = segments.first else {
            Issue.record("expected one attachment segment")
            return
        }
        #expect(block.blockId == "a")
    }

    @Test("two consecutive images merge into one gallery")
    func twoImages() {
        let segments = MessageDisplaySegments.segments(for: [imageBlock("a"), imageBlock("b")])
        #expect(counts(segments) == ["gallery:2"])
    }

    @Test("three consecutive images merge into one gallery")
    func threeImages() {
        let segments = MessageDisplaySegments.segments(for: [
            imageBlock("a"), imageBlock("b"), imageBlock("c"),
        ])
        #expect(counts(segments) == ["gallery:3"])
    }

    @Test("four consecutive images merge into one gallery")
    func fourImages() {
        let segments = MessageDisplaySegments.segments(for: [
            imageBlock("a"), imageBlock("b"), imageBlock("c"), imageBlock("d"),
        ])
        #expect(counts(segments) == ["gallery:4"])
    }

    @Test("five or more images merge into one gallery that keeps every payload")
    func fiveImages() {
        let segments = MessageDisplaySegments.segments(for: [
            imageBlock("a"), imageBlock("b"), imageBlock("c"), imageBlock("d"), imageBlock("e"),
        ])
        #expect(counts(segments) == ["gallery:5"])
        guard case .imageGallery(let payloads) = segments.first else {
            Issue.record("expected a gallery")
            return
        }
        #expect(payloads.count == 5)
    }

    @Test("mixed text and image runs keep their authored order")
    func mixedOrder() {
        let segments = MessageDisplaySegments.segments(for: [
            textBlock("t1"),
            imageBlock("i1"),
            imageBlock("i2"),
            textBlock("t2"),
            imageBlock("i3"),
            fileBlock("f1"),
        ])
        #expect(counts(segments) == [
            "block:t1", "gallery:2", "block:t2", "attachment:i3", "block:f1",
        ])
    }

    @Test("a non-image attachment never joins an image gallery")
    func nonImageAttachmentUnaffected() {
        let segments = MessageDisplaySegments.segments(for: [fileBlock("f1"), imageBlock("i1")])
        #expect(counts(segments) == ["block:f1", "attachment:i1"])

        let fileOnly = MessageDisplaySegments.segments(for: [fileBlock("f1"), fileBlock("f2")])
        #expect(counts(fileOnly) == ["block:f1", "block:f2"])
    }

    @Test("empty blocks produce no segments")
    func emptyBlocks() {
        #expect(MessageDisplaySegments.segments(for: []).isEmpty)
    }

    @Test("gallery identity is stable and unique per run")
    func galleryIdentity() {
        let first = MessageDisplaySegments.segments(for: [imageBlock("a"), imageBlock("b")])
        let second = MessageDisplaySegments.segments(for: [imageBlock("a"), imageBlock("b")])
        let other = MessageDisplaySegments.segments(for: [imageBlock("c"), imageBlock("d")])
        #expect(first.count == 1 && second.count == 1 && other.count == 1)
        #expect(first[0].id == second[0].id)
        #expect(first[0].id != other[0].id)
    }

    @Test("the payload image predicate matches the card predicate")
    func imagePredicate() {
        #expect(InlineImageAttachmentSupport.isImage(imageBlock("a").payload))
        #expect(!InlineImageAttachmentSupport.isImage(fileBlock("f1").payload))
        #expect(InlineImageAttachmentSupport.isImage(mediaType: "image/heic"))
        #expect(InlineImageAttachmentSupport.isImage(mediaType: " IMAGE/PNG "))
        #expect(InlineImageAttachmentSupport.isImage(mediaType: "image/avif"))
        #expect(!InlineImageAttachmentSupport.isImage(mediaType: "application/pdf"))
        // Vectors and unknown image subtypes cannot be decoded by the raster
        // pipeline; they stay file cards instead of a permanent placeholder.
        #expect(!InlineImageAttachmentSupport.isImage(mediaType: "image/svg+xml"))
        #expect(!InlineImageAttachmentSupport.isImage(mediaType: "image"))
        #expect(!InlineImageAttachmentSupport.isImage(mediaType: ""))
    }
}
