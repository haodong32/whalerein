// Tests for the inline image attachment state mapping, fixed-frame sizing and
// gallery geometry.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Inline image attachment model")
struct InlineImageAttachmentModelTests {
    private let session = SessionRef(hostId: "host", sessionId: "session")

    private func attachment(
        width: UInt32 = 1_200,
        height: UInt32 = 800,
        available: Bool = true,
        localPath: String? = nil,
        size: UInt64 = 2_048
    ) -> InlineImageAttachment {
        InlineImageAttachment(
            mediaType: "image/png",
            name: "image.png",
            size: size,
            available: available,
            reference: "ref-1",
            cacheKey: "cache-1",
            width: width,
            height: height,
            localPath: localPath
        )
    }

    private func transfer(
        state: TransferState,
        received: UInt64 = 0,
        total: UInt64 = 0,
        localPath: String? = nil,
        verified: Bool = false
    ) -> AttachmentTransfer {
        AttachmentTransfer(
            attachmentRef: "ref-1",
            cacheKey: "cache-1",
            origin: .auto,
            session: session,
            direction: .download,
            name: "image.png",
            mediaType: "image/png",
            state: state,
            received: received,
            total: total,
            localPath: localPath,
            verified: verified,
            result: nil,
            error: nil,
            export: nil,
            generation: 0
        )
    }

    private func state(
        _ attachment: InlineImageAttachment,
        transfer: AttachmentTransfer?,
        existing: Set<URL> = []
    ) -> InlineImageState {
        InlineImageAttachmentModel.state(
            for: attachment,
            transfer: transfer,
            fileExists: { existing.contains($0) }
        )
    }

    // MARK: - State mapping

    @Test("a hydrated local path renders immediately without a transfer")
    func hydratedLocalPathLoads() {
        let url = URL(fileURLWithPath: "/tmp/hydrated.png")
        let result = state(attachment(localPath: url.path), transfer: nil, existing: [url])
        #expect(result == .loaded(url))
    }

    @Test("a hydrated path missing on disk falls back to the transfer state")
    func missingHydratedFileFallsBack() {
        let url = URL(fileURLWithPath: "/tmp/hydrated.png")
        let queued = transfer(state: .queued, received: 1, total: 4)
        let result = state(attachment(localPath: url.path), transfer: queued, existing: [])
        #expect(result == .downloading(progress: 0.25))
    }

    @Test("queued and running transfers show progress")
    func queuedAndRunningShowProgress() {
        #expect(state(attachment(), transfer: transfer(state: .queued)) == .downloading(progress: 0))
        #expect(
            state(attachment(), transfer: transfer(state: .running, received: 50, total: 200))
                == .downloading(progress: 0.25)
        )
    }

    @Test("needsManualDownload shows the manual capsule with the largest known size")
    func needsManualDownloadCapsule() {
        let result = state(
            attachment(size: 900),
            transfer: transfer(state: .needsManualDownload, total: 4_000)
        )
        #expect(result == .needsManualDownload(size: 4_000))

        let knownOnly = state(
            attachment(size: 900),
            transfer: transfer(state: .needsManualDownload, total: 0)
        )
        #expect(knownOnly == .needsManualDownload(size: 900))
    }

    @Test("a completed verified transfer renders the local file")
    func completedTransferLoads() {
        let url = URL(fileURLWithPath: "/tmp/verified.png")
        let completed = transfer(state: .completed, localPath: url.path, verified: true)
        #expect(state(attachment(), transfer: completed, existing: [url]) == .loaded(url))
    }

    @Test("a completed transfer whose file vanished becomes retry")
    func completedMissingFileRetries() {
        let url = URL(fileURLWithPath: "/tmp/verified.png")
        let completed = transfer(state: .completed, localPath: url.path, verified: true)
        #expect(state(attachment(), transfer: completed, existing: []) == .failed)
    }

    @Test("failed, cancelled and unavailable states map to actionable placeholders")
    func failureStates() {
        #expect(state(attachment(), transfer: transfer(state: .failed)) == .failed)
        #expect(
            state(attachment(), transfer: transfer(state: .cancelled))
                == .needsManualDownload(size: 2_048)
        )
        #expect(
            state(attachment(available: false), transfer: transfer(state: .failed))
                == .unavailable
        )
        #expect(state(attachment(available: false), transfer: nil) == .unavailable)
    }

    @Test("no transfer yet is a loading placeholder for an available image")
    func noTransferLoadsPlaceholder() {
        #expect(state(attachment(), transfer: nil) == .downloading(progress: 0))
    }

    @Test("the loaded URL helper returns only verified local files")
    func loadedURLHelper() {
        let url = URL(fileURLWithPath: "/tmp/hydrated.png")
        #expect(
            InlineImageAttachmentModel.loadedURL(
                for: attachment(localPath: url.path),
                transfer: nil,
                fileExists: { $0 == url }
            ) == url
        )
        #expect(
            InlineImageAttachmentModel.loadedURL(
                for: attachment(),
                transfer: nil,
                fileExists: { _ in false }
            ) == nil
        )
    }

    // MARK: - Fixed frame

    @Test("frame keeps the image ratio inside the height clamp")
    func frameUsesRatioAndClamps() {
        let wide = InlineImageAttachmentModel.frame(for: attachment(width: 1_000, height: 200))
        #expect(wide.width == 300)
        #expect(wide.height == 120, "a very wide image is clamped to the 120pt floor")

        let tall = InlineImageAttachmentModel.frame(for: attachment(width: 200, height: 1_000))
        #expect(tall.width == 300)
        #expect(tall.height == 360, "a very tall image is clamped to the 360pt ceiling")

        let square = InlineImageAttachmentModel.frame(for: attachment(width: 100, height: 100))
        #expect(square == CGSize(width: 300, height: 300))
    }

    @Test("missing dimensions fall back to a 4:3 frame")
    func frameFallsBackToFourThree() {
        let frame = InlineImageAttachmentModel.frame(for: attachment(width: 0, height: 0))
        #expect(frame.width == 300)
        #expect(frame.height == 225)
    }

    @Test("the frame width follows the available width")
    func frameHonorsAvailableWidth() {
        let frame = InlineImageAttachmentModel.frame(
            for: attachment(width: 100, height: 100),
            availableWidth: 200
        )
        #expect(frame == CGSize(width: 200, height: 200))
    }

    // MARK: - Gallery geometry

    @Test("gallery heights and overflow counts follow the design")
    func galleryGeometry() {
        #expect(InlineImageGalleryLayout.height(count: 2) == 160)
        #expect(InlineImageGalleryLayout.height(count: 3) == 220)
        #expect(InlineImageGalleryLayout.height(count: 4) == 240)
        #expect(InlineImageGalleryLayout.height(count: 7) == 240)
        #expect(InlineImageGalleryLayout.visibleCount(2) == 2)
        #expect(InlineImageGalleryLayout.visibleCount(7) == 4)
        #expect(InlineImageGalleryLayout.overflowCount(4) == 0)
        #expect(InlineImageGalleryLayout.overflowCount(5) == 1)
        #expect(InlineImageGalleryLayout.overflowCount(9) == 5)
        #expect(InlineImageGalleryLayout.cellFrames(count: 2).count == 2)
        #expect(InlineImageGalleryLayout.cellFrames(count: 3).count == 3)
        #expect(InlineImageGalleryLayout.cellFrames(count: 6).count == 4)
    }

    @Test("gallery cells fill the total width exactly for two, three and four images")
    func galleryCellWidths() {
        let spacing = InlineImageGalleryLayout.spacing
        let two = InlineImageGalleryLayout.cellFrames(count: 2)
        #expect(two[0].width + two[1].width + spacing == InlineImageGalleryLayout.width)

        let three = InlineImageGalleryLayout.cellFrames(count: 3)
        #expect(abs(three[0].width + three[1].width + spacing - InlineImageGalleryLayout.width) < 0.001)
        #expect(abs(three[1].height * 2 + spacing - three[0].height) < 0.001)

        let four = InlineImageGalleryLayout.cellFrames(count: 4)
        #expect(four[0].width + four[1].width + spacing == InlineImageGalleryLayout.width)
        #expect(four[0].height + four[2].height + spacing == InlineImageGalleryLayout.height(count: 4))
    }

    @Test("byte counts render a human-readable size")
    func byteCount() {
        #expect(!InlineImageAttachmentModel.byteCount(2_400_000).isEmpty)
    }

    // MARK: - Tool-result attachments

    @Test("a tool-result attachment maps onto the inline attachment model")
    func toolAttachmentMapping() {
        let toolAttachment = ToolAttachment(
            mediaType: "image/png",
            name: "screenshot.png",
            size: 4_096,
            available: true,
            reference: "ref-tool",
            cacheKey: "cache-tool",
            width: 640,
            height: 480,
            localPath: "/tmp/tool.png"
        )
        let attachment = InlineImageAttachment(toolAttachment)

        #expect(attachment.mediaType == "image/png")
        #expect(attachment.name == "screenshot.png")
        #expect(attachment.size == 4_096)
        #expect(attachment.reference == "ref-tool")
        #expect(attachment.transferKey == "cache-tool")
        #expect(attachment.isImage)
        #expect(attachment.pixelSize == CGSize(width: 640, height: 480))

        let file = ToolAttachment(
            mediaType: "application/pdf",
            name: "trace.pdf",
            size: 19,
            available: true,
            reference: "ref-file",
            cacheKey: "cache-file",
            width: 0,
            height: 0,
            localPath: nil
        )
        #expect(!InlineImageAttachment(file).isImage)
        #expect(InlineImageAttachment(file).pixelSize == nil)
    }

    @Test("The download capsule never claims a zero-byte size")
    func downloadCapsuleTitleFallsBackWhenTheSizeIsUnknown() {
        let sizeLess = InlineImageAttachmentModel.downloadCapsuleTitle(
            size: 0,
            sizedFormat: "Download %@",
            sizeLess: "Download"
        )
        #expect(sizeLess == "Download")

        let sized = InlineImageAttachmentModel.downloadCapsuleTitle(
            size: 2_048,
            sizedFormat: "Download %@",
            sizeLess: "Download"
        )
        #expect(sized.hasPrefix("Download "))
        #expect(!sized.lowercased().contains("zero"))
    }
}
