// Display segmentation for one message body.
//
// Rust sends blocks in authored order. The transcript renders text/notices in
// place but needs image attachments grouped: a run of two or more consecutive
// image attachments becomes one gallery, while a lone image keeps the plain
// inline-image treatment. Everything else keeps its original order, so mixed
// text/image bodies never reorder content.

import Foundation
import WhaleReinMobile

enum MessageDisplaySegment: Equatable, Identifiable {
    /// Any non-image block, in original order (text, notice, file attachment).
    case block(TimelineBlock)
    /// Exactly one image attachment.
    case attachment(TimelineBlock)
    /// Two or more consecutive image attachments rendered as one gallery.
    case imageGallery([BlockPayload])

    var id: String {
        switch self {
        case .block(let block):
            return "block:\(block.blockId)"
        case .attachment(let block):
            return "attachment:\(block.blockId)"
        case .imageGallery(let payloads):
            let anchor = payloads.first.flatMap(Self.imageAnchor) ?? "gallery"
            return "gallery:\(anchor):\(payloads.count)"
        }
    }

    private static func imageAnchor(_ payload: BlockPayload) -> String? {
        guard let attachment = InlineImageAttachment(payload) else { return nil }
        return attachment.transferKey
    }
}

enum MessageDisplaySegments {
    /// Attachment segments for a user-authored row, in authored order.
    ///
    /// User bubbles keep text in their own padded block, so only attachment
    /// blocks participate here. Committed raster images use the same inline
    /// single/gallery presentation as assistant rows (automatic ensure →
    /// hydrate → lightbox); non-image files and optimistic local attachments
    /// (empty reference, not yet known to Core) stay on the attachment-card
    /// path.
    static func userAttachmentSegments(for blocks: [TimelineBlock]) -> [MessageDisplaySegment] {
        var result: [MessageDisplaySegment] = []
        var imageRun: [TimelineBlock] = []

        func flushImageRun() {
            guard !imageRun.isEmpty else { return }
            if imageRun.count == 1, let block = imageRun.first {
                result.append(.attachment(block))
            } else {
                result.append(.imageGallery(imageRun.map(\.payload)))
            }
            imageRun.removeAll(keepingCapacity: true)
        }

        for block in blocks {
            guard case .attachment = block.payload else { continue }
            if let attachment = InlineImageAttachment(block.payload),
               attachment.isImage,
               !attachment.reference.isEmpty {
                imageRun.append(block)
            } else {
                // Non-image files and optimistic local attachments break an
                // image run and keep the existing attachment-card rendering.
                flushImageRun()
                result.append(.block(block))
            }
        }
        flushImageRun()
        return result
    }

    /// Groups `blocks` for display. Only consecutive image attachments merge;
    /// a text or file block always breaks the run.
    static func segments(for blocks: [TimelineBlock]) -> [MessageDisplaySegment] {
        var result: [MessageDisplaySegment] = []
        var run: [TimelineBlock] = []

        func flushRun() {
            guard !run.isEmpty else { return }
            if run.count == 1, let block = run.first {
                result.append(.attachment(block))
            } else {
                result.append(.imageGallery(run.map(\.payload)))
            }
            run.removeAll(keepingCapacity: true)
        }

        for block in blocks {
            if InlineImageAttachmentSupport.isImage(block.payload) {
                run.append(block)
                continue
            }
            flushRun()
            result.append(.block(block))
        }
        flushRun()
        return result
    }
}
