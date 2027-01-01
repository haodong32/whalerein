// Pure presentation logic for one inline image attachment.
//
// The view derives every visible decision from this file: the transfer state
// that maps to an image / progress / download capsule / retry / unavailable
// placeholder, the fixed frame that never changes height after decode, and the
// gallery layout counts. No UIKit, no bridge, no file I/O beyond the injected
// existence probe, so the rules are unit-testable.

import CoreGraphics
import Foundation
import WhaleReinMobile

/// Image/non-image classification shared by the segmenter and the views.
enum InlineImageAttachmentSupport {
    /// Raster formats the shared pipeline can actually decode. `image/svg+xml`
    /// and other vector/unknown `image/*` types stay file cards: treating them
    /// as inline images would leave a permanent placeholder.
    private static let rasterMediaTypes: Set<String> = [
        "image/png",
        "image/jpeg",
        "image/jpg",
        "image/gif",
        "image/heic",
        "image/heif",
        "image/webp",
        "image/bmp",
        "image/x-ms-bmp",
        "image/tiff",
        "image/avif",
    ]

    static func isImage(mediaType: String) -> Bool {
        rasterMediaTypes.contains(mediaType.trimmingCharacters(in: .whitespacesAndNewlines).lowercased())
    }

    static func isImage(_ payload: BlockPayload) -> Bool {
        guard case .attachment(let mediaType, _, _, _, _, _, _, _, _) = payload else {
            return false
        }
        return isImage(mediaType: mediaType)
    }
}

/// Display copy of one attachment block, decoupled from the generated payload
/// so views can pass it as a plain value.
struct InlineImageAttachment: Equatable, Sendable {
    let mediaType: String
    let name: String
    let size: UInt64
    let available: Bool
    let reference: String
    let cacheKey: String
    let width: UInt32
    let height: UInt32
    let localPath: String?

    init?(_ payload: BlockPayload) {
        guard case .attachment(
            let mediaType,
            let name,
            let size,
            let available,
            let reference,
            let cacheKey,
            let width,
            let height,
            let localPath
        ) = payload else {
            return nil
        }
        self.init(
            mediaType: mediaType,
            name: name,
            size: size,
            available: available,
            reference: reference,
            cacheKey: cacheKey,
            width: width,
            height: height,
            localPath: localPath
        )
    }

    init(
        mediaType: String,
        name: String,
        size: UInt64,
        available: Bool,
        reference: String,
        cacheKey: String = "",
        width: UInt32 = 0,
        height: UInt32 = 0,
        localPath: String? = nil
    ) {
        self.mediaType = mediaType
        self.name = name
        self.size = size
        self.available = available
        self.reference = reference
        self.cacheKey = cacheKey
        self.width = width
        self.height = height
        self.localPath = localPath
    }

    /// The identity Core uses for the cached bytes. Old Hosts omit it; the
    /// occurrence reference is then the fallback key.
    var transferKey: String {
        cacheKey.isEmpty ? reference : cacheKey
    }

    /// Tool-result attachments share the attachment payload shape.
    init(_ toolAttachment: ToolAttachment) {
        self.init(
            mediaType: toolAttachment.mediaType,
            name: toolAttachment.name,
            size: toolAttachment.size,
            available: toolAttachment.available,
            reference: toolAttachment.reference,
            cacheKey: toolAttachment.cacheKey,
            width: toolAttachment.width,
            height: toolAttachment.height,
            localPath: toolAttachment.localPath
        )
    }

    var isImage: Bool {
        InlineImageAttachmentSupport.isImage(mediaType: mediaType)
    }

    /// Intrinsic pixel size when Core reported one.
    var pixelSize: CGSize? {
        guard width > 0, height > 0 else { return nil }
        return CGSize(width: CGFloat(width), height: CGFloat(height))
    }
}

/// The one state an inline image renders.
enum InlineImageState: Equatable, Sendable {
    /// A verified local file the view can decode.
    case loaded(URL)
    /// Core is fetching the bytes (progress 0...1, 0 when unknown).
    case downloading(progress: Double)
    /// Automatic prefetch exceeded the tier budget; tap asks for it explicitly.
    case needsManualDownload(size: UInt64)
    /// A started transfer failed; tap retries explicitly.
    case failed
    /// The source no longer has the attachment.
    case unavailable
}

enum InlineImageAttachmentModel {
    static let maxWidth: CGFloat = 300
    static let minHeight: CGFloat = 120
    static let maxHeight: CGFloat = 360
    static let fallbackAspect: CGFloat = 4.0 / 3.0
    static let cornerRadius: CGFloat = 14

    /// Maps the payload plus the live transfer into the render state.
    ///
    /// A hydrated `local_path` wins so a relaunch paints the cached image
    /// before any transfer exists. A completed-but-missing local file falls
    /// back to retry, never to a blank frame.
    static func state(
        for attachment: InlineImageAttachment,
        transfer: AttachmentTransfer?,
        fileExists: (URL) -> Bool = { FileManager.default.fileExists(atPath: $0.path) }
    ) -> InlineImageState {
        if let url = hydratedURL(for: attachment, fileExists: fileExists) {
            return .loaded(url)
        }
        guard let transfer else {
            return attachment.available ? .downloading(progress: 0) : .unavailable
        }
        switch transfer.state {
        case .queued, .running:
            return .downloading(progress: progressFraction(of: transfer))
        case .needsManualDownload:
            return .needsManualDownload(size: max(transfer.total, attachment.size))
        case .completed:
            if let url = verifiedURL(of: transfer), fileExists(url) {
                return .loaded(url)
            }
            return attachment.available ? .failed : .unavailable
        case .failed:
            return attachment.available ? .failed : .unavailable
        case .cancelled:
            return attachment.available
                ? .needsManualDownload(size: max(transfer.total, attachment.size))
                : .unavailable
        }
    }

    /// The verified URL a loaded state points at, for lightbox item building.
    static func loadedURL(
        for attachment: InlineImageAttachment,
        transfer: AttachmentTransfer?,
        fileExists: (URL) -> Bool = { FileManager.default.fileExists(atPath: $0.path) }
    ) -> URL? {
        guard case .loaded(let url) = state(
            for: attachment,
            transfer: transfer,
            fileExists: fileExists
        ) else { return nil }
        return url
    }

    /// Fixed display frame: width capped at 300pt, natural ratio preserved, and
    /// the height clamped to 120...360pt so a wild ratio cannot resize the row
    /// after decode. Unknown dimensions fall back to 4:3.
    static func frame(
        for attachment: InlineImageAttachment,
        availableWidth: CGFloat = maxWidth
    ) -> CGSize {
        let width = min(maxWidth, max(availableWidth, 1))
        let ratio: CGFloat
        if let pixel = attachment.pixelSize {
            ratio = pixel.width / pixel.height
        } else {
            ratio = fallbackAspect
        }
        let naturalHeight = width / ratio
        let height = min(max(naturalHeight, minHeight), maxHeight)
        return CGSize(width: width, height: height)
    }

    static func progressFraction(of transfer: AttachmentTransfer) -> Double {
        guard transfer.total > 0 else { return 0 }
        return min(max(Double(transfer.received) / Double(transfer.total), 0), 1)
    }

    /// Human byte count for the download capsule.
    static func byteCount(_ size: UInt64) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(size), countStyle: .file)
    }

    /// Title for the manual-download capsule.
    ///
    /// A zero size means the Host did not report a byte count, not an empty
    /// file, so the capsule must fall back to the size-less verb instead of
    /// claiming "Download Zero KB".
    static func downloadCapsuleTitle(
        size: UInt64,
        sizedFormat: String,
        sizeLess: String
    ) -> String {
        guard size > 0 else { return sizeLess }
        return String(format: sizedFormat, byteCount(size))
    }

    private static func hydratedURL(
        for attachment: InlineImageAttachment,
        fileExists: (URL) -> Bool
    ) -> URL? {
        guard let path = attachment.localPath, !path.isEmpty else { return nil }
        let url = URL(fileURLWithPath: path)
        return fileExists(url) ? url : nil
    }

    private static func verifiedURL(of transfer: AttachmentTransfer) -> URL? {
        guard transfer.verified, let path = transfer.localPath, !path.isEmpty else {
            return nil
        }
        return URL(fileURLWithPath: path)
    }
}

/// Gallery layout counts and cell geometry. Two images render as one row, three
/// as a main image plus a stacked pair, and four or more as a 2x2 grid with an
/// overflow badge on the last cell.
enum InlineImageGalleryLayout {
    static let spacing: CGFloat = 4
    static let width: CGFloat = 300
    static let maximumVisible = 4

    static func visibleCount(_ count: Int) -> Int {
        min(max(count, 0), maximumVisible)
    }

    static func overflowCount(_ count: Int) -> Int {
        max(count - maximumVisible, 0)
    }

    static func height(count: Int) -> CGFloat {
        switch count {
        case 0, 1: return 0
        case 2: return 160
        case 3: return 220
        default: return 240
        }
    }

    /// Frames for the visible cells in a gallery of `count` images.
    static func cellFrames(count: Int, totalWidth: CGFloat = width) -> [CGSize] {
        let visible = visibleCount(count)
        guard visible > 0 else { return [] }
        let total = min(totalWidth, 1_000)
        switch count {
        case 2:
            let cellWidth = (total - spacing) / 2
            let height = height(count: count)
            return Array(repeating: CGSize(width: cellWidth, height: height), count: 2)
        case 3:
            let mainWidth = (total - spacing) * 0.6
            let sideWidth = total - spacing - mainWidth
            let height = height(count: count)
            let sideHeight = (height - spacing) / 2
            return [
                CGSize(width: mainWidth, height: height),
                CGSize(width: sideWidth, height: sideHeight),
                CGSize(width: sideWidth, height: sideHeight),
            ]
        default:
            let height = height(count: count)
            let cellWidth = (total - spacing) / 2
            let cellHeight = (height - spacing) / 2
            return Array(
                repeating: CGSize(width: cellWidth, height: cellHeight),
                count: maximumVisible
            )
        }
    }
}
