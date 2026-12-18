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
