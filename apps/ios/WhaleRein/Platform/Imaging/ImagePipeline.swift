// Display-sized image decoding for local attachment files.
//
// Views never decode an image file themselves: the architecture gate rejects
// `UIImage(contentsOfFile:)`, `UIImage(data:)`, `CGImageSource*` and
// `AsyncImage` outside this directory. Decoding happens on a background queue,
// every bitmap is bounded by the requested pixel size, and the cache is billed
// in decoded bytes so a long transcript cannot accumulate full-resolution
// images.

import Foundation
import ImageIO
import UIKit

/// Decodes local attachment images at their display size and caches the
/// resulting bitmaps under a fixed byte budget.
final class ImagePipeline: @unchecked Sendable {
    static let shared = ImagePipeline()

    private static let countLimit = 256
    /// Decoded-byte budget shared by thumbnails, inline images and the
    /// full-screen viewer. 48 MiB holds a lightbox page plus the visible inline
    /// rows without letting a long transcript pin every bitmap.
    private static let costLimit = 48 * 1024 * 1024
    /// Hard cap for a full-screen decode. The viewer may ask for fewer pixels
    /// but never more, so a large attachment cannot allocate an unbounded
    /// bitmap.
    static let fullImageMaxPixel = 4_096

    /// One decode shared by every caller that asked for the same key. A class so
    /// the owning caller can prove the table still stores *this* decode before
    /// removing that entry.
    private final class DecodeJob {
        let task: Task<UIImage?, Never>

        init(task: Task<UIImage?, Never>) {
            self.task = task
        }
    }

    /// A decode to await plus the identity state it was registered under. Only
    /// the creator (`isOwner`) may cache the bitmap or retract the entry.
    private struct DecodeTicket {
        let job: DecodeJob
        let generation: Int
        let isOwner: Bool
    }

    /// The outcome of the initial lookup: either a cache hit, or a decode to
    /// await.
    private enum Lookup {
        case cached(UIImage)
        case decode(DecodeTicket)
    }

    private let cache: NSCache<NSString, UIImage>
    private let lock = NSLock()

    /// Advanced by `purge()`. A decode records the generation it started under
    /// and may only cache its bitmap while that generation is still current, so
    /// pixels decoded for an identity that has been switched or revoked can
    /// never re-enter the cache.
    private var generation = 0
    private var inFlight: [String: DecodeJob] = [:]
    /// Maps `<path>|<maxPixel>` to the identity-qualified cache key of a
    /// decoded bitmap, so `cachedImage` can answer without stat-ing the file.
    /// Written only when a decode commits a bitmap and cleared by `purge()`.
    private var identityIndex: [String: String] = [:]
    /// Maps `<path>` to `(maxPixel, cacheKey)` of the largest decoded bitmap
    /// currently indexed for that file, so opening the full-screen viewer can
    /// paint the inline bitmap immediately on frame 0 while the full-res
    /// decode finishes in the background. Cleared atomically by `purge()`.
    private var largestByPath: [String: (maxPixel: Int, key: String)] = [:]
    private var startedDecodes = 0
    private var joinedDecodes = 0
    private let decodeQueue = DispatchQueue(
        label: "com.whalerein.ios.image-decode",
        qos: .userInitiated,
        attributes: .concurrent
    )
    private let decoder: @Sendable (URL, Int) -> UIImage?
    private var memoryObserver: NSObjectProtocol?

    init(decoder: @escaping @Sendable (URL, Int) -> UIImage? = ImagePipeline.downsample) {
        self.decoder = decoder
        cache = NSCache<NSString, UIImage>()
        cache.countLimit = Self.countLimit
        cache.totalCostLimit = Self.costLimit
        memoryObserver = NotificationCenter.default.addObserver(
            forName: UIApplication.didReceiveMemoryWarningNotification,
            object: nil,
            queue: nil
        ) { [weak self] _ in
            self?.purge()
        }
    }

    deinit {
        if let memoryObserver {
            NotificationCenter.default.removeObserver(memoryObserver)
        }
    }

    /// Drops every cached bitmap and fences off decodes that started before the
    /// call.
    ///
    /// The system memory warning calls this, and identity exits call it so a
    /// bitmap decoded for one identity never outlives it. The generation bump,
    /// the pending-entry reset and the cache clear happen atomically under the
    /// lock, so a decode that finishes after this call fails its generation
    /// check and cannot repopulate the cache. The captured tasks are cancelled
    /// after the lock is released so a cancellation handler cannot re-enter the
    /// pipeline.
    func purge() {
        let pending: [Task<UIImage?, Never>] = lock.withLock {
            generation += 1
            let tasks = inFlight.values.map(\.task)
            inFlight.removeAll()
            identityIndex.removeAll()
            largestByPath.removeAll()
            cache.removeAllObjects()
            return tasks
        }
        for task in pending {
            task.cancel()
        }
    }

    /// Returns a bitmap whose longest side is at most `pointSize * scale`.
    ///
    /// Concurrent callers for the same file and pixel size share one decode.
    /// The cache key includes the file's size and modification date, so an
    /// overwritten attachment re-decodes instead of showing stale pixels.
    func displayImage(at url: URL, fitting pointSize: CGFloat, scale: CGFloat) async -> UIImage? {
        let maxPixel = Self.maxPixel(pointSize: pointSize, scale: scale)
        guard maxPixel >= 1 else { return nil }
        return await image(at: url, maxPixel: maxPixel)
    }

    /// Returns a full-screen bitmap whose longest side is at most `maxPixel`.
    ///
    /// The viewer needs more pixels than a transcript thumbnail but must stay
    /// bounded: `maxPixel` is clamped to `fullImageMaxPixel`. The decode shares
    /// the same single-flight table, identity generation and purge fence as
    /// `displayImage`, and the bitmap is billed against the same decoded-byte
    /// budget.
    func fullImage(at url: URL, maxPixel: Int = ImagePipeline.fullImageMaxPixel) async -> UIImage? {
        await image(at: url, maxPixel: Self.fullPixelBudget(for: maxPixel))
    }

    /// Synchronous, memory-only lookup for an already-decoded bitmap.
    ///
    /// This performs no filesystem access: a previously decoded entry is
    /// resolved through the identity index instead of stat-ing the file, so a
    /// scrolling view can paint a decoded image in the same frame without
    /// blocking on I/O. A miss means the caller must fall back to the async
    /// `displayImage`/`fullImage` entry point.
    func cachedImage(at url: URL, fitting pointSize: CGFloat, scale: CGFloat) -> UIImage? {
        let maxPixel = Self.maxPixel(pointSize: pointSize, scale: scale)
        guard maxPixel >= 1 else { return nil }
        let identity = Self.identityKey(url: url, maxPixel: maxPixel)
        let key: String? = lock.withLock { identityIndex[identity] }
        guard let key else { return nil }
        return cache.object(forKey: key as NSString)
    }

    /// Synchronous, memory-only lookup for a full-screen bitmap.
    ///
    /// Checks the exact full-screen budget first, then falls back to the
    /// largest already-decoded bitmap for the same file (such as the inline
    /// transcript render), so the zoom transition paints an image on frame 0
    /// instead of flashing a blank canvas or spinner.
    func cachedFullImage(at url: URL, maxPixel: Int = ImagePipeline.fullImageMaxPixel) -> UIImage? {
        let budget = Self.fullPixelBudget(for: maxPixel)
        guard budget >= 1 else { return nil }
        let identity = Self.identityKey(url: url, maxPixel: budget)
        let (exactKey, fallbackKey): (String?, String?) = lock.withLock {
            (identityIndex[identity], largestByPath[url.path]?.key)
        }
        if let exactKey, let exact = cache.object(forKey: exactKey as NSString) {
            return exact
        }
        if let fallbackKey, let fallback = cache.object(forKey: fallbackKey as NSString) {
            return fallback
        }
        return nil
    }

    /// Shared decode/cache path used by every async entry point.
    private func image(at url: URL, maxPixel: Int) async -> UIImage? {
        let key = Self.cacheKey(url: url, maxPixel: maxPixel)
        if let cached = cache.object(forKey: key as NSString) {
            return cached
        }

        let lookup: Lookup = lock.withLock {
            if let existing = inFlight[key] {
                joinedDecodes += 1
                return .decode(DecodeTicket(job: existing, generation: generation, isOwner: false))
            }
            // A decode may have finished between the fast path above and this
            // lock. Caching and the entry removal are atomic under this lock, so
            // re-checking the cache here means a key is always either in
            // `inFlight` or cached, and a caller never starts a duplicate decode.
            if let cached = cache.object(forKey: key as NSString) {
                return .cached(cached)
            }
            let task = Task.detached(priority: .userInitiated) { [decodeQueue, decoder] in
                await withCheckedContinuation { continuation in
                    decodeQueue.async {
                        continuation.resume(returning: decoder(url, maxPixel))
                    }
                }
            }
            let job = DecodeJob(task: task)
            inFlight[key] = job
            startedDecodes += 1
            return .decode(DecodeTicket(job: job, generation: generation, isOwner: true))
        }

        switch lookup {
        case .cached(let image):
            return image
        case .decode(let ticket):
            let decoded = await ticket.job.task.value
            let identityStillCurrent = lock.withLock {
                // Only the decode's creator retracts its own entry, so a caller
                // waiting on a purge-fenced decode cannot delete the entry of a
                // newer decode registered under the same key.
                if ticket.isOwner, inFlight[key] === ticket.job {
                    inFlight[key] = nil
                }
                // A purge during the decode advances the generation and cancels
                // the task; either check alone covers the normal path, but the
                // pair also covers a purge that lands before cancellation
                // reaches the task. The fence gates the return as well as the
                // cache write, so a caller that started before the purge cannot
                // render pixels decoded for the previous identity.
                guard ticket.generation == generation, !ticket.job.task.isCancelled else {
                    return false
                }
                guard ticket.isOwner, let decoded else { return true }
                cache.setObject(decoded, forKey: key as NSString, cost: Self.cost(of: decoded))
                identityIndex[Self.identityKey(url: url, maxPixel: maxPixel)] = key
                if largestByPath[url.path].map({ maxPixel >= $0.maxPixel }) ?? true {
                    largestByPath[url.path] = (maxPixel, key)
                }
                return true
            }
            return identityStillCurrent ? decoded : nil
        }
    }

    /// Test-only: number of decodes this pipeline has started. Concurrent
    /// callers sharing one key must leave this at one.
    var startedDecodeCountForTesting: Int {
        lock.withLock { startedDecodes }
    }

    /// Test-only: number of callers that joined an existing in-flight decode
    /// instead of starting their own. Tests use it to prove a second caller is
    /// really sharing the decode before purging.
    var joinedDecodeCountForTesting: Int {
        lock.withLock { joinedDecodes }
    }

    /// Test-only: number of registered in-flight decodes, so a test can prove
    /// `purge()` lands while a decode is running instead of racing a timer.
    var inFlightCountForTesting: Int {
        lock.withLock { inFlight.count }
    }

    // MARK: - Upload encoding

    /// Longest edge of the smallest bitmap the upload encoder will produce. A
    /// picked image that cannot fit the byte bound even at this size is refused
    /// rather than silently degraded into an unreadable thumbnail.
    static let minUploadPixelEdge = 96

    /// JPEG qualities tried at each downscale step, best first. The encoder
    /// stops at the first result that fits the byte bound.
    static let uploadQualitySteps: [CGFloat] = [0.9, 0.8, 0.7, 0.6, 0.5]

    /// Re-encodes a picked image as an upload-ready JPEG bounded by `maxBytes`.
    ///
    /// Photos, camera captures and clipboard images arrive at full resolution,
    /// but the wire bound applies to the encoded payload. Staging therefore asks
    /// the image pipeline (the only image-IO owner) to downscale and re-encode
    /// until the JPEG fits. Returns `nil` when even the smallest useful render
    /// stays over the bound.
    static func uploadJPEGData(for image: UIImage, maxBytes: Int) -> Data? {
        guard maxBytes > 0, let sourceEdge = pixelEdge(of: image), sourceEdge > 0 else {
            return nil
        }
        var edge = sourceEdge
        while edge >= minUploadPixelEdge {
            let candidate = resized(image, longestEdge: edge)
            for quality in uploadQualitySteps {
                guard let data = candidate.jpegData(compressionQuality: quality) else { continue }
                if data.count <= maxBytes { return data }
            }
            edge = Int((Double(edge) * 0.72).rounded(.down))
        }
        return nil
    }

    /// Re-encodes an originally encoded image file (for example a HEIC photo
    /// library item) through the same bounded JPEG encoder.
    static func uploadJPEGData(forEncodedData data: Data, maxBytes: Int) -> Data? {
        guard let image = UIImage(data: data) else { return nil }
        return uploadJPEGData(for: image, maxBytes: maxBytes)
    }

    private static func pixelEdge(of image: UIImage) -> Int? {
        let width = Int((image.size.width * image.scale).rounded())
        let height = Int((image.size.height * image.scale).rounded())
        if width > 0 || height > 0 {
            return max(width, height)
        }
        if let cgImage = image.cgImage {
            return max(cgImage.width, cgImage.height)
        }
        return nil
    }

    /// Draws the image into a scale-1 renderer so the encoded pixel size matches
    /// `longestEdge` and respects EXIF orientation (`image.size` already reflects
    /// `imageOrientation`, whereas `cgImage.width/height` does not).
    private static func resized(_ image: UIImage, longestEdge: Int) -> UIImage {
        guard let sourceEdge = pixelEdge(of: image), sourceEdge > longestEdge else {
            return image
        }
        let ratio = CGFloat(longestEdge) / CGFloat(sourceEdge)
        let sourceWidth = image.size.width * image.scale
        let sourceHeight = image.size.height * image.scale
        let target = CGSize(
            width: max(1, (sourceWidth * ratio).rounded()),
            height: max(1, (sourceHeight * ratio).rounded())
        )
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        format.opaque = true
        return UIGraphicsImageRenderer(size: target, format: format).image { context in
            UIColor.white.setFill()
            context.fill(CGRect(origin: .zero, size: target))
            image.draw(in: CGRect(origin: .zero, size: target))
        }
    }

    /// Test-only probe for the bitmap cached under this key. `NSCache` does not
    /// expose membership, and the fence tests must prove a key is absent.
    func cachedImageForTesting(
        at url: URL,
        fitting pointSize: CGFloat,
        scale: CGFloat
    ) -> UIImage? {
        let maxPixel = Self.maxPixel(pointSize: pointSize, scale: scale)
        return cache.object(forKey: Self.cacheKey(url: url, maxPixel: maxPixel) as NSString)
    }

    static func downsampleForTesting(url: URL, maxPixel: Int) -> UIImage? {
        downsample(url: url, maxPixel: maxPixel)
    }

    /// The bounded pixel budget a full-size decode may actually use.
    static func fullPixelBudget(for maxPixel: Int) -> Int {
        min(max(maxPixel, 1), fullImageMaxPixel)
    }

    private static func maxPixel(pointSize: CGFloat, scale: CGFloat) -> Int {
        Int((pointSize * max(scale, 1)).rounded(.up))
    }

    private static func identityKey(url: URL, maxPixel: Int) -> String {
        "\(url.path)|\(maxPixel)"
    }

    private static func downsample(url: URL, maxPixel: Int) -> UIImage? {
        let sourceOptions = [kCGImageSourceShouldCache: false] as CFDictionary
        guard let source = CGImageSourceCreateWithURL(url as CFURL, sourceOptions) else {
            return nil
        }
        let options: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceShouldCacheImmediately: true,
            kCGImageSourceThumbnailMaxPixelSize: maxPixel,
        ]
        guard let cgImage = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary) else {
            return nil
        }
        return UIImage(cgImage: cgImage)
    }

    private static func cacheKey(url: URL, maxPixel: Int) -> String {
        let values = try? url.resourceValues(forKeys: [.contentModificationDateKey, .fileSizeKey])
        let modified = values?.contentModificationDate?.timeIntervalSince1970 ?? 0
        let size = values?.fileSize ?? 0
        return "\(url.path)|\(modified)|\(size)|\(maxPixel)"
    }

    private static func cost(of image: UIImage) -> Int {
        guard let cgImage = image.cgImage else { return 0 }
        return cgImage.bytesPerRow * cgImage.height
    }
}
