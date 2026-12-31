// Local upload staging: app-private copies, image re-encoding under the wire
// bound, sandbox file guards, and the launch orphan sweep. Synthetic files only.

import Foundation
import Testing
import UIKit
@testable import WhaleRein

@MainActor
@Suite("Local upload staging")
struct LocalUploadStagingTests {
    @Test func prepareCreatesAnExcludedPrivateDirectory() throws {
        let harness = try Harness()
        defer { harness.remove() }
        let staging = harness.staging()

        let root = try staging.prepare()

        #expect(FileManager.default.fileExists(atPath: root.path))
        let values = try root.resourceValues(forKeys: [.isExcludedFromBackupKey])
        #expect(values.isExcludedFromBackup == true)
    }

    @Test func stagingAPhotoReencodesItAsABoundedJPEG() throws {
        let harness = try Harness()
        defer { harness.remove() }
        let staging = harness.staging()
        let data = try #require(Self.imageData(width: 1_600, height: 1_200, quality: 0.95))

        let upload = try staging.stageImageData(data, name: "IMG_4029.png", kind: .photo)

        #expect(upload.kind == .photo)
        #expect(upload.mediaType == "image/jpeg")
        #expect(upload.name == "IMG_4029.jpg", "upload images travel as JPEG")
        #expect(upload.sizeBytes <= LocalUploadStaging.maxImageBytes)
        #expect(FileManager.default.fileExists(atPath: upload.stagingPath))
        let written = try Data(contentsOf: upload.fileURL)
        #expect(written.count == upload.sizeBytes)
        #expect(written.prefix(2) == Data([0xFF, 0xD8]))
    }

    @Test func stagingAPastedImageUsesTheProvidedKind() throws {
        let harness = try Harness()
        defer { harness.remove() }
        let staging = harness.staging()
        let image = Self.plainImage(width: 640, height: 480)

        let upload = try staging.stageImage(image, name: "Screenshot.png", kind: .photo)

        #expect(upload.kind == .photo)
        #expect(upload.name == "Screenshot.jpg")
        #expect(upload.sizeBytes > 0)
    }

    @Test func stagingRejectsAnImageThatCannotFitTheImageBound() throws {
        let harness = try Harness()
        defer { harness.remove() }
        let staging = harness.staging(maxImageBytes: 64)
        let data = try #require(Self.imageData(width: 320, height: 240, quality: 0.9))

        #expect(throws: LocalUploadStagingError.imageEncodingFailed) {
            try staging.stageImageData(data, name: "tiny.png", kind: .photo)
        }
    }

    @Test func stagingRejectsUndecodableImageData() throws {
        let harness = try Harness()
        defer { harness.remove() }
        let staging = harness.staging()

        #expect(throws: LocalUploadStagingError.imageEncodingFailed) {
            try staging.stageImageData(Data("not an image".utf8), name: "bogus.png", kind: .photo)
        }
    }

    @Test func stagingAFileCopiesBytesAndKeepsTheMediaType() throws {
        let harness = try Harness()
        defer { harness.remove() }
        let staging = harness.staging()
        let source = harness.directory.appendingPathComponent("notes.txt")
        let body = Data("hello from the Files app".utf8)
        try body.write(to: source)

        let upload = try staging.stageFile(at: source)

        #expect(upload.kind == .file)
        #expect(upload.name == "notes.txt")
        #expect(upload.mediaType == "text/plain")
        #expect(upload.sizeBytes == body.count)
        #expect(try Data(contentsOf: upload.fileURL) == body)
    }

    @Test func stagingAFileRejectsAFileOverTheSandboxGuard() throws {
        let harness = try Harness()
        defer { harness.remove() }
        let staging = harness.staging(maxFileBytes: 8)
        let source = harness.directory.appendingPathComponent("big.log")
        try Data(repeating: 0x41, count: 64).write(to: source)

        #expect(throws: LocalUploadStagingError.fileTooLarge(limitBytes: 8)) {
            try staging.stageFile(at: source)
        }
    }

    @Test func stagingAFileRejectsAMissingSource() throws {
        let harness = try Harness()
        defer { harness.remove() }
        let staging = harness.staging()
        let missing = harness.directory.appendingPathComponent("missing.pdf")

        #expect(throws: LocalUploadStagingError.unreadableSource) {
            try staging.stageFile(at: missing)
        }
    }

    @Test func sameNameFilesGetDistinctStagingPaths() throws {
        let harness = try Harness()
        defer { harness.remove() }
        let staging = harness.staging()
        let source = harness.directory.appendingPathComponent("report.md")
        try Data("# report".utf8).write(to: source)

        let first = try staging.stageFile(at: source)
        let second = try staging.stageFile(at: source)

        #expect(first.stagingPath != second.stagingPath)
        #expect(FileManager.default.fileExists(atPath: first.stagingPath))
        #expect(FileManager.default.fileExists(atPath: second.stagingPath))
    }

    @Test func sweepOrphansKeepsReferencedFilesOnly() throws {
        let harness = try Harness()
        defer { harness.remove() }
        let staging = harness.staging()
        let source = harness.directory.appendingPathComponent("keep.txt")
        try Data("keep".utf8).write(to: source)
        let kept = try staging.stageFile(at: source)
        let orphan = try staging.stageFile(at: source)

        let removed = staging.sweepOrphans(referencedPaths: [kept.stagingPath])

        #expect(removed == 1)
        #expect(FileManager.default.fileExists(atPath: kept.stagingPath))
        #expect(!FileManager.default.fileExists(atPath: orphan.stagingPath))
    }

    @Test func sweepKeepsRecentAndReferencedFiles() throws {
        let harness = try Harness()
        defer { harness.remove() }
        let now = Date()
        let staging = harness.staging(now: now)
        let source = harness.directory.appendingPathComponent("draft.txt")
        try Data("draft".utf8).write(to: source)
        let abandoned = try staging.stageFile(at: source)
        let recent = try staging.stageFile(at: source)
        try FileManager.default.setAttributes(
            [.modificationDate: now.addingTimeInterval(-8 * 24 * 60 * 60)],
            ofItemAtPath: abandoned.stagingPath
        )
        let keptByReference = try staging.stageFile(at: source)
        try FileManager.default.setAttributes(
            [.modificationDate: now.addingTimeInterval(-8 * 24 * 60 * 60)],
            ofItemAtPath: keptByReference.stagingPath
        )

        let removed = staging.sweepOrphans(
            referencedPaths: [keptByReference.stagingPath],
            olderThan: 7 * 24 * 60 * 60
        )

        #expect(removed == 1)
        #expect(!FileManager.default.fileExists(atPath: abandoned.stagingPath))
        #expect(FileManager.default.fileExists(atPath: recent.stagingPath))
        #expect(FileManager.default.fileExists(atPath: keptByReference.stagingPath))
    }

    @Test func sweepIsANoOpWhenTheDirectoryDoesNotExist() throws {
        let harness = try Harness()
        defer { harness.remove() }
        let staging = harness.staging()

        #expect(staging.sweepOrphans(referencedPaths: []) == 0)
    }

    @Test func sanitizedNameReplacesPathUnsafeRunes() {
        #expect(LocalUploadStaging.sanitizedName("../../etc/passwd") == ".._.._etc_passwd")
        #expect(LocalUploadStaging.sanitizedName("a\nb\u{0}c") == "a_b_c")
        #expect(LocalUploadStaging.sanitizedName("   ") == "attachment")
    }

    @Test func sanitizedNameKeepsTheExtensionWhenTruncating() {
        let long = String(repeating: "x", count: 200) + ".pdf"

        let sanitized = LocalUploadStaging.sanitizedName(long)

        #expect(sanitized.count <= LocalUploadStaging.maxNameLength)
        #expect(sanitized.hasSuffix(".pdf"))
    }

    @Test func jpegNameFollowsTheEncodedFormat() {
        #expect(LocalUploadStaging.jpegName(for: "IMG_0001.HEIC") == "IMG_0001.jpg")
        #expect(LocalUploadStaging.jpegName(for: "screenshot.png") == "screenshot.jpg")
        #expect(LocalUploadStaging.jpegName(for: "") == "attachment.jpg")
    }

    // MARK: - Fixtures

    private struct Harness {
        let directory: URL

        init() throws {
            directory = FileManager.default.temporaryDirectory
                .appendingPathComponent("LocalUploadStagingTests-\(UUID().uuidString)", isDirectory: true)
            try FileManager.default.createDirectory(
                at: directory,
                withIntermediateDirectories: true
            )
        }

        func staging(
            maxImageBytes: Int = LocalUploadStaging.maxImageBytes,
            maxFileBytes: Int = LocalUploadStaging.maxFileBytes,
            now: Date = Date()
        ) -> LocalUploadStaging {
            LocalUploadStaging(
                rootDirectory: directory.appendingPathComponent("UploadStaging", isDirectory: true),
                maxImageBytes: maxImageBytes,
                maxFileBytes: maxFileBytes,
                now: { now }
            )
        }

        func remove() {
            try? FileManager.default.removeItem(at: directory)
        }
    }

    private static func plainImage(width: Int, height: Int) -> UIImage {
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        let renderer = UIGraphicsImageRenderer(
            size: CGSize(width: width, height: height),
            format: format
        )
        return renderer.image { context in
            UIColor.systemPink.setFill()
            context.fill(CGRect(x: 0, y: 0, width: width, height: height))
        }
    }

    private static func imageData(width: Int, height: Int, quality: CGFloat) -> Data? {
        plainImage(width: width, height: height).jpegData(compressionQuality: quality)
    }

    @Test func stageFileCompressesOversizedRasterImage() throws {
        let harness = try Harness()
        defer { harness.remove() }
        let sourceURL = harness.directory.appendingPathComponent("big-photo.png")
        let pngData = try #require(Self.plainImage(width: 600, height: 400).pngData())
        try pngData.write(to: sourceURL, options: .atomic)

        let staging = LocalUploadStaging(
            rootDirectory: harness.directory.appendingPathComponent("staging", isDirectory: true),
            maxImageBytes: max(1, pngData.count - 1),
            maxFileBytes: 10 * 1024 * 1024,
            encodeJPEG: { _, _, _ in Data(repeating: 0xAB, count: 128) }
        )
        let staged = try staging.stageFile(at: sourceURL)
        #expect(staged.mediaType == "image/jpeg")
        #expect(staged.name == "big-photo.jpg")
        #expect(staged.sizeBytes == 128)
    }
}
