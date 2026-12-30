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

    /// Bitmap attachments and galleries; these may sit flush inside a bubble.
    var isImageSegment: Bool {
        switch self {
        case .attachment, .imageGallery: true
        case .block: false
        }
    }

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
