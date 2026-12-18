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
    private static let costLimit = 24 * 1024 * 1024

    private let cache: NSCache<NSString, UIImage>
    private let lock = NSLock()
    private var inFlight: [String: Task<UIImage?, Never>] = [:]
    private let decodeQueue = DispatchQueue(
        label: "com.whalerein.ios.image-decode",
        qos: .userInitiated,
        attributes: .concurrent
    )
    private var memoryObserver: NSObjectProtocol?

    init() {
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

    /// Drops every cached bitmap. The system memory warning calls this; tests
    /// call it directly.
    func purge() {
        cache.removeAllObjects()
    }

    /// Returns a bitmap whose longest side is at most `pointSize * scale`.
    ///
    /// Concurrent callers for the same file and pixel size share one decode.
    /// The cache key includes the file's size and modification date, so an
    /// overwritten attachment re-decodes instead of showing stale pixels.
    func displayImage(at url: URL, fitting pointSize: CGFloat, scale: CGFloat) async -> UIImage? {
        let maxPixel = Self.maxPixel(pointSize: pointSize, scale: scale)
        guard maxPixel >= 1 else { return nil }
        let key = Self.cacheKey(url: url, maxPixel: maxPixel)
        if let cached = cache.object(forKey: key as NSString) {
            return cached
        }
        let task: Task<UIImage?, Never> = lock.withLock {
            if let existing = inFlight[key] {
                return existing
            }
            let task = Task.detached(priority: .userInitiated) { [decodeQueue] in
                await withCheckedContinuation { continuation in
                    decodeQueue.async {
                        continuation.resume(returning: Self.downsample(url: url, maxPixel: maxPixel))
                    }
                }
            }
            inFlight[key] = task
            return task
        }
        let decoded = await task.value
        lock.withLock { inFlight[key] = nil }
        guard let decoded, !Task.isCancelled else { return nil }
        cache.setObject(decoded, forKey: key as NSString, cost: Self.cost(of: decoded))
        return decoded
    }

    private static func maxPixel(pointSize: CGFloat, scale: CGFloat) -> Int {
        Int((pointSize * max(scale, 1)).rounded(.up))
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
