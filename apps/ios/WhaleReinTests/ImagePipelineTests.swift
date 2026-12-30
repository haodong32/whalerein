// Attachment image decoding: display-sized bitmaps, a bounded cache and a
// clean miss for files that are gone. Synthetic images only.

import Foundation
import Testing
import UIKit
@testable import WhaleRein

@MainActor
@Suite("Image pipeline")
struct ImagePipelineTests {
    @Test func downscalesToTheRequestedPixelSize() async throws {
        let fixture = try Fixture(width: 1_200, height: 900)
        defer { fixture.remove() }

        let result = await ImagePipeline().displayImage(at: fixture.url, fitting: 44, scale: 3)
        let decoded = try #require(result)

        #expect(decoded.size.width <= 132)
        #expect(decoded.size.height <= 132)
        #expect(abs(decoded.size.width / decoded.size.height - 4.0 / 3.0) < 0.02)
    }

    @Test func reusesTheDecodedBitmapForTheSameFileAndSize() async throws {
        let fixture = try Fixture(width: 640, height: 480)
        defer { fixture.remove() }
        let pipeline = ImagePipeline()

        let firstImage = await pipeline.displayImage(at: fixture.url, fitting: 44, scale: 2)
        let secondImage = await pipeline.displayImage(at: fixture.url, fitting: 44, scale: 2)
        let first = try #require(firstImage)
        let second = try #require(secondImage)

        #expect(first === second)
    }

    @Test func purgeDropsTheCachedBitmap() async throws {
        let fixture = try Fixture(width: 640, height: 480)
        defer { fixture.remove() }
        let pipeline = ImagePipeline()

        let firstImage = await pipeline.displayImage(at: fixture.url, fitting: 44, scale: 2)
        pipeline.purge()
        let secondImage = await pipeline.displayImage(at: fixture.url, fitting: 44, scale: 2)
        let first = try #require(firstImage)
        let second = try #require(secondImage)

        #expect(first !== second)
    }

    @Test func purgeFencesAnInFlightDecodeFromRepopulatingTheCache() async throws {
        let fixture = try Fixture(width: 640, height: 480)
        defer { fixture.remove() }
        let decodeStarted = DispatchSemaphore(value: 0)
        let allowDecodeToFinish = DispatchSemaphore(value: 0)
        let firstDecode = LockFlag()
        let pipeline = ImagePipeline { url, maxPixel in
            if firstDecode.claim() {
                decodeStarted.signal()
                allowDecodeToFinish.wait()
            }
            return ImagePipeline.downsampleForTesting(url: url, maxPixel: maxPixel)
        }
        let pendingDecode = Task.detached {
            await pipeline.displayImage(at: fixture.url, fitting: 44, scale: 2)
        }

        decodeStarted.wait()
        #expect(pipeline.inFlightCountForTesting == 1, "the decode should be registered as in flight before purge")
        #expect(pipeline.startedDecodeCountForTesting == 1)

        pipeline.purge()
        #expect(pipeline.inFlightCountForTesting == 0, "purge must clear the pending table synchronously")
        #expect(
            pipeline.cachedImageForTesting(at: fixture.url, fitting: 44, scale: 2) == nil,
            "purge must drop the cached bitmaps synchronously"
        )
        allowDecodeToFinish.signal()

        let fenced = await pendingDecode.value
        #expect(fenced == nil, "a caller awaiting a pre-purge decode must not render the old identity's pixels")
        #expect(
            pipeline.cachedImageForTesting(at: fixture.url, fitting: 44, scale: 2) == nil,
            "a decode started before purge must not repopulate the cache"
        )
        #expect(pipeline.startedDecodeCountForTesting == 1, "the fenced decode must not start another one")

        // A caller after the purge decodes again; only that decode may be cached.
        let fresh = try #require(await pipeline.displayImage(at: fixture.url, fitting: 44, scale: 2))
        #expect(pipeline.startedDecodeCountForTesting == 2)
        #expect(pipeline.cachedImageForTesting(at: fixture.url, fitting: 44, scale: 2) === fresh)
    }

    @Test func purgeFencesWaitersThatJoinedAnInFlightDecode() async throws {
        let fixture = try Fixture(width: 640, height: 480)
        defer { fixture.remove() }
        let decodeStarted = DispatchSemaphore(value: 0)
        let allowDecodeToFinish = DispatchSemaphore(value: 0)
        let pipeline = ImagePipeline { url, maxPixel in
            decodeStarted.signal()
            allowDecodeToFinish.wait()
            return ImagePipeline.downsampleForTesting(url: url, maxPixel: maxPixel)
        }
        let owner = Task.detached {
            await pipeline.displayImage(at: fixture.url, fitting: 44, scale: 2)
        }

        decodeStarted.wait()
        #expect(pipeline.inFlightCountForTesting == 1, "the owner decode should be registered as in flight")

        let waiter = Task.detached {
            await pipeline.displayImage(at: fixture.url, fitting: 44, scale: 2)
        }
        var joined = 0
        for _ in 0..<10_000 {
            joined = pipeline.joinedDecodeCountForTesting
            if joined == 1 { break }
            await Task.yield()
        }
        #expect(joined == 1, "the second caller should have joined the in-flight decode")

        pipeline.purge()
        allowDecodeToFinish.signal()

        let ownerImage = await owner.value
        let waiterImage = await waiter.value
        #expect(ownerImage == nil)
        #expect(waiterImage == nil, "a waiter on a pre-purge decode must not receive the old identity's pixels")
        #expect(pipeline.startedDecodeCountForTesting == 1, "the waiter shared the owner's decode instead of starting another")
        #expect(
            pipeline.cachedImageForTesting(at: fixture.url, fitting: 44, scale: 2) == nil,
            "a purge-fenced decode must not repopulate the cache"
        )
    }

    @Test func concurrentCallersShareExactlyOneDecode() async throws {
        let fixture = try Fixture(width: 2_400, height: 1_800)
        defer { fixture.remove() }
        let pipeline = ImagePipeline()

        let images: [UIImage?] = await withTaskGroup(
            of: UIImage?.self,
            returning: [UIImage?].self
        ) { group in
            for _ in 0..<8 {
                group.addTask {
                    await pipeline.displayImage(at: fixture.url, fitting: 44, scale: 2)
                }
            }
            var results: [UIImage?] = []
            for await image in group {
                results.append(image)
            }
            return results
        }

        #expect(images.count == 8)
        let decoded = images.compactMap { $0 }
        #expect(decoded.count == 8, "every concurrent caller should receive the decoded bitmap")
        #expect(pipeline.startedDecodeCountForTesting == 1, "concurrent callers must share exactly one decode")
        let first = try #require(decoded.first)
        #expect(decoded.allSatisfy { $0 === first }, "all callers must receive the same decoded bitmap")
    }

    @Test func missingFileDecodesToNil() async throws {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("missing-\(UUID().uuidString).jpg")
        let decoded = await ImagePipeline().displayImage(at: url, fitting: 44, scale: 2)

        #expect(decoded == nil)
    }
}

private struct Fixture {
    let directory: URL
    let url: URL

    init(width: Int, height: Int) throws {
        directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("ImagePipelineTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        url = directory.appendingPathComponent("fixture.jpg")

        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        let renderer = UIGraphicsImageRenderer(
            size: CGSize(width: width, height: height),
            format: format
        )
        let image = renderer.image { context in
            UIColor.systemBlue.setFill()
            context.fill(CGRect(x: 0, y: 0, width: width, height: height))
        }
        let data = try #require(image.jpegData(compressionQuality: 0.8))
        try data.write(to: url)
    }

    func remove() {
        try? FileManager.default.removeItem(at: directory)
    }
}

private final class LockFlag: @unchecked Sendable {
    private let lock = NSLock()
    private var claimed = false

    func claim() -> Bool {
        lock.withLock {
            if claimed { return false }
            claimed = true
            return true
        }
    }
}

@MainActor
@Suite("Image pipeline full-screen lookup")
struct ImagePipelineFullLookupTests {
    private func fixtureImage() throws -> URL {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("whalerein-full-lookup-\(UUID().uuidString).png")
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        let renderer = UIGraphicsImageRenderer(size: CGSize(width: 120, height: 80), format: format)
        let image = renderer.image { context in
            UIColor.systemTeal.setFill()
            context.fill(CGRect(x: 0, y: 0, width: 120, height: 80))
        }
        let data = try #require(image.pngData())
        try data.write(to: url, options: .atomic)
        return url
    }

    @Test func a_decoded_full_image_is_available_to_the_synchronous_lookup() async throws {
        let url = try fixtureImage()
        defer { try? FileManager.default.removeItem(at: url) }
        ImagePipeline.shared.purge()
        #expect(ImagePipeline.shared.cachedFullImage(at: url, maxPixel: 900) == nil)
        let decoded = await ImagePipeline.shared.fullImage(at: url, maxPixel: 900)
        #expect(decoded != nil)
        #expect(ImagePipeline.shared.cachedFullImage(at: url, maxPixel: 900) != nil)
        ImagePipeline.shared.purge()
        #expect(ImagePipeline.shared.cachedFullImage(at: url, maxPixel: 900) == nil)
    }
}
