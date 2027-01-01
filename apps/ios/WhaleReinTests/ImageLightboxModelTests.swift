// Tests for the native image viewer's presentation model and the
// `ImagePipeline` entry points the viewer relies on.

import Foundation
import Testing
import UIKit
@testable import WhaleRein

@MainActor
@Suite("Image lightbox model")
struct ImageLightboxModelTests {
    private static let firstURL = URL(fileURLWithPath: "/tmp/whalerein-lightbox-first.png")
    private static let secondURL = URL(fileURLWithPath: "/tmp/whalerein-lightbox-second.png")
    private static let thirdURL = URL(fileURLWithPath: "/tmp/whalerein-lightbox-third.png")

    private static func item(
        _ url: URL,
        name: String = "image.png",
        sizes: (Int, Int)? = nil
    ) -> ImageLightboxItem {
        ImageLightboxItem(
            url: url,
            name: name,
            byteSize: 2_048,
            pixelWidth: sizes?.0,
            pixelHeight: sizes?.1
        )
    }

    private static func makeModel(
        items: [ImageLightboxItem]? = nil,
        initialIndex: Int = 0,
        existing: Set<URL>? = nil,
        outcome: ImageLightboxSaveOutcome = .saved
    ) -> ImageLightboxModel {
        let resolved = items ?? [item(firstURL), item(secondURL), item(thirdURL)]
        return ImageLightboxModel(
            items: resolved,
            initialIndex: initialIndex,
            fileExists: { url in
                guard let existing else { return true }
                return existing.contains(url)
            },
            save: { _ in outcome }
        )
    }

    // MARK: - Paging

    @Test("paging clamps an out-of-range index and stops at both ends")
    func pagingClampsIntoRange() {
        let items = [Self.item(Self.firstURL), Self.item(Self.secondURL), Self.item(Self.thirdURL)]

        #expect(Self.makeModel(items: items, initialIndex: 99).index == 2)
        #expect(Self.makeModel(items: items, initialIndex: -4).index == 0)

        let model = Self.makeModel(items: items)
        model.select(-1)
        #expect(model.index == 0)
        #expect(!model.canPageBackward)

        model.select(99)
        #expect(model.index == 2)
        #expect(!model.canPageForward)

        model.pageBackward()
        #expect(model.index == 1)
        #expect(model.canPageForward && model.canPageBackward)

        model.pageForward()
        #expect(model.index == 2)
        model.pageForward()
        #expect(model.index == 2, "paging past the last page must clamp, not wrap")

        #expect(ImageLightboxModel.clampedIndex(1, count: 0) == 0)
    }

    @Test("an empty item list stays at index zero and reports no current item")
    func emptyItemsStayAtZero() {
        let model = Self.makeModel(items: [], initialIndex: 5)

        #expect(model.index == 0)
        #expect(model.current == nil)
        #expect(!model.canPageForward)
        #expect(!model.canPageBackward)
        #expect(model.shareItems.isEmpty)
        #expect(model.pageLabel.contains("0"))
        #expect(model.metadataLines().isEmpty)
    }

    @Test("changing pages resets zoom and the transient save state")
    func pageChangeResetsInteractionState() async {
        let model = Self.makeModel()
        model.setZoom(3.5)
        await model.save()
        #expect(model.saveState == .saved)

        model.pageForward()

        #expect(model.index == 1)
        #expect(model.zoomScale == ImageLightboxModel.minZoom)
        #expect(model.saveState == .idle)
    }

    // MARK: - Zoom

    @Test("zoom clamps to 1x through 4x and double tap toggles 1x and 2.5x")
    func zoomClampsAndDoubleTapToggles() {
        let model = Self.makeModel()

        #expect(model.zoomScale == 1)
        model.setZoom(0.25)
        #expect(model.zoomScale == 1)
        model.setZoom(9)
        #expect(model.zoomScale == 4)

        model.setZoom(1)
        #expect(model.doubleTapTarget() == 2.5)
        model.toggleZoom()
        #expect(model.zoomScale == 2.5)
        #expect(model.doubleTapTarget() == 1)
        model.toggleZoom()
        #expect(model.zoomScale == 1)

        model.setZoom(0.5)
        #expect(model.zoomScale == 1)
        model.magnify(by: 10)
        #expect(model.zoomScale == 4)
        model.magnify(by: 0.01)
        #expect(model.zoomScale == 1)

        #expect(ImageLightboxModel.clampedZoom(.nan) == 1)
        #expect(ImageLightboxModel.clampedZoom(.infinity) == 4)
        #expect(ImageLightboxModel.doubleTapTarget(for: 4) == 1)
    }

    @Test("a zoomed page refuses the dismiss drag")
    func zoomedPageRefusesDismissDrag() {
        let model = Self.makeModel()
        #expect(model.canDragDismiss)
        model.setZoom(2)
        #expect(!model.canDragDismiss)
    }

    // MARK: - Drag dismiss

    @Test("drag dismiss commits at the distance or velocity threshold")
    func dragDismissDecisionAtThreshold() {
        let threshold = ImageLightboxModel.dismissTranslationThreshold

        #expect(ImageLightboxModel.dragDismissDecision(
            translation: CGSize(width: 0, height: threshold - 1),
            velocity: .zero
        ) == .cancel)
        #expect(ImageLightboxModel.dragDismissDecision(
            translation: CGSize(width: 0, height: threshold),
            velocity: .zero
        ) == .dismiss)
        #expect(ImageLightboxModel.dragDismissDecision(
            translation: CGSize(width: 0, height: 8),
            velocity: CGSize(width: 0, height: ImageLightboxModel.dismissVelocityThreshold)
        ) == .dismiss)
        #expect(ImageLightboxModel.dragDismissDecision(
            translation: CGSize(width: 0, height: 8),
            velocity: CGSize(width: 0, height: ImageLightboxModel.dismissVelocityThreshold - 1)
        ) == .cancel)
        #expect(ImageLightboxModel.dragDismissDecision(
            translation: CGSize(width: 0, height: -200),
            velocity: .zero
        ) == .cancel)
        #expect(ImageLightboxModel.dragDismissDecision(
            translation: CGSize(width: 200, height: 10),
            velocity: .zero
        ) == .cancel)
    }

    @Test("drag progress runs from zero to one and clamps")
    func dragProgressClamps() {
        #expect(ImageLightboxModel.dragProgress(translation: .zero) == 0)
        #expect(ImageLightboxModel.dragProgress(
            translation: CGSize(width: 0, height: -50)
        ) == 0)
        let half = ImageLightboxModel.dismissTranslationThreshold
        #expect(ImageLightboxModel.dragProgress(
            translation: CGSize(width: 0, height: half)
        ) == 0.5)
        #expect(ImageLightboxModel.dragProgress(
            translation: CGSize(width: 0, height: 10_000)
        ) == 1)

        let model = Self.makeModel()
        #expect(model.dragProgress(translation: CGSize(width: 0, height: half)) == 0.5)
        #expect(model.dragDismissDecision(
            translation: CGSize(width: 0, height: half),
            velocity: .zero
        ) == .dismiss)
    }

    // MARK: - Share

    @Test("share items are limited to the current page while its file exists")
    func shareItemsExcludeMissingFiles() {
        let existing: Set<URL> = [Self.firstURL]
        let model = Self.makeModel(
            items: [
                Self.item(Self.firstURL),
                Self.item(Self.secondURL),
            ],
            existing: existing
        )

        #expect(model.shareItems == [Self.firstURL])
        model.pageForward()
        #expect(model.shareItems.isEmpty, "a cleaned-up local file must not be shared")
    }

    // MARK: - Save pipeline

    @Test("each photo-library outcome maps to its save state")
    func saveOutcomeMapsToState() async {
        let cases: [(ImageLightboxSaveOutcome, ImageLightboxModel.SaveState)] = [
            (.saved, .saved),
            (.failed, .failed),
            (.permissionDenied, .permissionDenied),
        ]
        for (outcome, expected) in cases {
            let model = Self.makeModel(outcome: outcome)
            #expect(model.saveState == .idle)
            #expect(model.canSave)
            await model.save()
            #expect(model.saveState == expected, "\(outcome)")
            #expect(!model.isSaving)
        }
    }

    @Test("saving is observable while the library call is in flight")
    func savingStateIsPublishedDuringSave() async {
        let probe = SaveProbe(outcome: .saved)
        let model = ImageLightboxModel(
            items: [Self.item(Self.firstURL)],
            fileExists: { _ in true },
            save: { await probe.save($0) }
        )

        let task = Task { await model.save() }
        await probe.waitUntilStarted()
        #expect(model.saveState == .saving)
        #expect(!model.canSave)

        await probe.finish()
        await task.value
        #expect(model.saveState == .saved)
    }

    @Test("a missing local file is never handed to the photo library")
    func saveSkipsMissingFile() async {
        let counter = CallCounter()
        let model = ImageLightboxModel(
            items: [Self.item(Self.firstURL)],
            fileExists: { _ in false },
            save: { _ in
                counter.bump()
                return .saved
            }
        )

        #expect(!model.canSave)
        await model.save()
        #expect(model.saveState == .idle)
        #expect(counter.value == 0)
    }

    // MARK: - Metadata and accessibility

    @Test("metadata carries the name, decoded dimensions and byte size")
    func metadataLinesReportImageFacts() {
        let model = Self.makeModel(items: [Self.item(Self.firstURL, name: "chart.png")])

        let initial = model.metadataLines()
        #expect(initial.first == "chart.png")
        #expect(initial.count == 2, "bytes without dimensions before the decode lands")

        model.recordPixelSize(width: 1_200, height: 800, at: 0)
        let lines = model.metadataLines()
        #expect(lines.count == 3)
        #expect(lines[1].contains("1200") && lines[1].contains("800"))

        model.recordPixelSize(width: 0, height: 0, at: 0)
        #expect(model.metadataLines().count == 3, "an invalid size is ignored")
    }

    @Test("a decoded bitmap never overwrites source pixel dimensions in the metadata")
    func recordPixelSizePreservesSuppliedSourceDimensions() {
        // Full-screen decodes are bounded to the display pixel budget, so a
        // 4032×3024 source reports a smaller bitmap (e.g. 2556×1917). The
        // metadata bar must keep the real source dimensions supplied by Core.
        let source = Self.item(Self.firstURL, name: "photo.heic", sizes: (4_032, 3_024))
        let model = Self.makeModel(items: [source])
        #expect(model.metadataLines()[1].contains("4032") && model.metadataLines()[1].contains("3024"))

        model.recordPixelSize(width: 2_556, height: 1_917, at: 0)

        let lines = model.metadataLines()
        #expect(lines.count == 3)
        #expect(lines[1].contains("4032") && lines[1].contains("3024"), "source dimensions must survive the decode report")
        #expect(!lines[1].contains("2556") && !lines[1].contains("1917"))
        #expect(model.current?.pixelWidth == 4_032)
        #expect(model.current?.pixelHeight == 3_024)

        // Unknown dimensions still fill in from the decoded bitmap.
        let unknown = Self.makeModel(items: [Self.item(Self.secondURL, name: "chart.png")])
        unknown.recordPixelSize(width: 1_200, height: 800, at: 0)
        #expect(unknown.current?.pixelWidth == 1_200)
        #expect(unknown.current?.pixelHeight == 800)
    }

    @Test("accessibility strings resolve through the localized keys")
    func accessibilityStringsAreLocalized() {
        let model = Self.makeModel()

        #expect(!model.closeAccessibilityLabel.isEmpty)
        #expect(!model.saveAccessibilityLabel.isEmpty)
        #expect(!model.shareAccessibilityLabel.isEmpty)
        #expect(!model.imageAccessibilityLabel.isEmpty)
        #expect(!model.dismissHint.isEmpty)
        #expect(model.pageLabel.contains("1"))
        #expect(model.pageLabel.contains("3"))
        #expect(model.closeAccessibilityLabel != L10nKey.conversationImageLightboxClose.rawValue)
    }

    // MARK: - Lightbox page load state (BUG-025)

    private static func syntheticImage(width: Int = 8, height: Int = 8) -> UIImage {
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        return UIGraphicsImageRenderer(
            size: CGSize(width: width, height: height),
            format: format
        ).image { context in
            UIColor.systemTeal.setFill()
            context.fill(CGRect(x: 0, y: 0, width: width, height: height))
        }
    }

    @Test("a fenced nil decode is retried once and publishes the loaded bitmap")
    func fencedDecodeRetriesOnceAndLoads() async {
        let full = Self.syntheticImage()
        let sequence = DecodeSequence([nil, full])
        let loader = RetryingImageLoader(
            url: Self.firstURL,
            decode: { await sequence.next() }
        )

        await loader.load()

        let calls = await sequence.callCount()
        #expect(calls == 2, "a purge-fenced nil must trigger exactly one retry")
        #expect(loader.phase == .loaded)
        #expect(loader.image === full)
    }

    @Test("a persistently nil decode ends failed after one retry instead of loading forever")
    func persistentNilEndsFailed() async {
        let sequence = DecodeSequence([nil, nil])
        let loader = RetryingImageLoader(
            url: Self.firstURL,
            decode: { await sequence.next() }
        )

        await loader.load()

        let calls = await sequence.callCount()
        #expect(calls == 2, "the loader must stop after one retry, not spin")
        #expect(loader.phase == .failed)
        #expect(loader.image == nil)
    }

    @Test("an explicit retry from the failed state starts a fresh decode and can recover")
    func explicitRetryRecoversFromFailedState() async {
        let full = Self.syntheticImage()
        let sequence = DecodeSequence([nil, nil, full])
        let loader = RetryingImageLoader(
            url: Self.firstURL,
            decode: { await sequence.next() }
        )

        await loader.load()
        #expect(loader.phase == .failed)
        let callsAfterFailure = await sequence.callCount()
        #expect(callsAfterFailure == 2)

        await loader.load()

        let callsAfterRetry = await sequence.callCount()
        #expect(callsAfterRetry == 3)
        #expect(loader.phase == .loaded)
        #expect(loader.image === full)
    }

    @Test("a cached inline fallback stays on screen when the full decode fails")
    func cachedFallbackSurvivesFailedFullDecode() async {
        let fallback = Self.syntheticImage(width: 16, height: 12)
        let sequence = DecodeSequence([nil, nil])
        let loader = RetryingImageLoader(
            url: Self.firstURL,
            cached: { fallback },
            decode: { await sequence.next() }
        )
        #expect(loader.image === fallback)

        await loader.load()

        let calls = await sequence.callCount()
        #expect(calls == 2)
        #expect(loader.phase == .failed)
        #expect(loader.image === fallback, "a failed full decode must not clear the cached fallback")
    }

    @Test("a retried full decode replaces the cached fallback with the full bitmap")
    func retriedFullDecodeReplacesFallback() async {
        let fallback = Self.syntheticImage(width: 16, height: 12)
        let full = Self.syntheticImage(width: 64, height: 48)
        let sequence = DecodeSequence([nil, full])
        let loader = RetryingImageLoader(
            url: Self.firstURL,
            cached: { fallback },
            decode: { await sequence.next() }
        )

        await loader.load()

        let calls = await sequence.callCount()
        #expect(calls == 2)
        #expect(loader.phase == .loaded)
        #expect(loader.image === full)
    }

    @Test("a real pipeline purge-fenced full decode retries once and loads")
    func realPipelinePurgeFenceRetriesOnce() async throws {
        let fixture = try ImageFixture(width: 640, height: 480)
        defer { fixture.remove() }
        let gate = BlockingDecodeGate()
        let firstDecode = FirstUseFlag()
        let pipeline = ImagePipeline { url, maxPixel in
            if firstDecode.claim() {
                gate.enterAndWait()
            }
            return ImagePipeline.downsampleForTesting(url: url, maxPixel: maxPixel)
        }
        let loader = RetryingImageLoader(
            url: fixture.url,
            cached: { pipeline.cachedFullImage(at: fixture.url, maxPixel: 512) },
            decode: { await pipeline.fullImage(at: fixture.url, maxPixel: 512) }
        )

        let load = Task { await loader.load() }
        await gate.waitUntilStarted()
        #expect(pipeline.inFlightCountForTesting == 1)
        #expect(pipeline.startedDecodeCountForTesting == 1)

        pipeline.purge()
        gate.release()
        await load.value

        #expect(pipeline.startedDecodeCountForTesting == 2, "the fenced decode must be retried exactly once")
        #expect(loader.phase == .loaded)
        let loaded = try #require(loader.image)
        #expect(max(loaded.size.width, loaded.size.height) <= 512)
        #expect(pipeline.cachedFullImage(at: fixture.url, maxPixel: 512) === loaded)
    }

    // MARK: - ImagePipeline entry points

    @Test("the synchronous lookup misses before any decode")
    func synchronousLookupMissesBeforeDecode() throws {
        let fixture = try ImageFixture(width: 640, height: 480)
        defer { fixture.remove() }
        let pipeline = ImagePipeline()

        #expect(pipeline.cachedImage(at: fixture.url, fitting: 44, scale: 2) == nil)
    }

    @Test("the synchronous lookup hits the bitmap an async decode just cached")
    func synchronousLookupHitsDecodedBitmap() async throws {
        let fixture = try ImageFixture(width: 640, height: 480)
        defer { fixture.remove() }
        let pipeline = ImagePipeline()

        let decodedImage = await pipeline.displayImage(at: fixture.url, fitting: 44, scale: 2)
        let decoded = try #require(decodedImage)
        let cached = try #require(pipeline.cachedImage(at: fixture.url, fitting: 44, scale: 2))

        #expect(cached === decoded)
        #expect(pipeline.cachedImage(at: fixture.url, fitting: 90, scale: 2) == nil)
    }

    @Test("purge invalidates the synchronous lookup")
    func purgeInvalidatesSynchronousLookup() async throws {
        let fixture = try ImageFixture(width: 640, height: 480)
        defer { fixture.remove() }
        let pipeline = ImagePipeline()

        _ = await pipeline.displayImage(at: fixture.url, fitting: 44, scale: 2)
        #expect(pipeline.cachedImage(at: fixture.url, fitting: 44, scale: 2) != nil)

        pipeline.purge()
        #expect(pipeline.cachedImage(at: fixture.url, fitting: 44, scale: 2) == nil)
    }

    @Test("the synchronous lookup never touches the file on disk")
    func synchronousLookupIsMemoryOnly() async throws {
        let fixture = try ImageFixture(width: 640, height: 480)
        defer { fixture.remove() }
        let pipeline = ImagePipeline()

        _ = await pipeline.displayImage(at: fixture.url, fitting: 44, scale: 2)
        fixture.remove()
        #expect(
            pipeline.cachedImage(at: fixture.url, fitting: 44, scale: 2) != nil,
            "a cached bitmap must be returnable without stat-ing the file"
        )
    }

    @Test("the full-size pixel budget is clamped to the hard cap")
    func fullPixelBudgetClamps() {
        #expect(ImagePipeline.fullPixelBudget(for: 10_000) == ImagePipeline.fullImageMaxPixel)
        #expect(ImagePipeline.fullImageMaxPixel == 4_096)
        #expect(ImagePipeline.fullPixelBudget(for: 1_024) == 1_024)
        #expect(ImagePipeline.fullPixelBudget(for: 0) == 1)
        #expect(ImagePipeline.fullPixelBudget(for: -20) == 1)
    }

    @Test("the full-size entry point decodes within its pixel budget")
    func fullImageDecodesWithinBudget() async throws {
        let fixture = try ImageFixture(width: 640, height: 480)
        defer { fixture.remove() }
        let pipeline = ImagePipeline()

        let decoded = await pipeline.fullImage(at: fixture.url, maxPixel: 512)
        let image = try #require(decoded)

        #expect(max(image.size.width, image.size.height) <= 512)
        #expect(image.size.width > 0 && image.size.height > 0)
        #expect(pipeline.cachedImage(at: fixture.url, fitting: 512, scale: 1) != nil)
    }
}

// MARK: - Test helpers

/// Suspends the injected save call so the test can observe the `saving` state.
private actor SaveProbe {
    private let outcome: ImageLightboxSaveOutcome
    private var started: CheckedContinuation<Void, Never>?
    private var release: CheckedContinuation<Void, Never>?
    private var callCount = 0

    init(outcome: ImageLightboxSaveOutcome) {
        self.outcome = outcome
    }

    func save(_ url: URL) async -> ImageLightboxSaveOutcome {
        callCount += 1
        started?.resume()
        started = nil
        await withCheckedContinuation { release = $0 }
        return outcome
    }

    func waitUntilStarted() async {
        guard callCount == 0 else { return }
        await withCheckedContinuation { started = $0 }
    }

    func finish() {
        release?.resume()
        release = nil
    }
}

private final class CallCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0

    var value: Int {
        lock.withLock { count }
    }

    func bump() {
        lock.withLock { count += 1 }
    }
}

/// Replies to successive decode attempts from a fixed script.
private actor DecodeSequence {
    private var responses: [UIImage?]
    private var calls = 0

    init(_ responses: [UIImage?]) {
        self.responses = responses
    }

    func next() -> UIImage? {
        calls += 1
        return responses.isEmpty ? nil : responses.removeFirst()
    }

    func callCount() -> Int { calls }
}

/// Pauses the first pipeline decode on its background queue until the test has
/// purged the pipeline, without blocking the main actor that drives the loader.
private final class BlockingDecodeGate: @unchecked Sendable {
    private let lock = NSLock()
    private var started = false
    private var waitSemaphore: DispatchSemaphore?
    private var startWaiter: CheckedContinuation<Void, Never>?

    /// Called from the pipeline's decode queue: signals the test and blocks
    /// this one decode until `release()`.
    func enterAndWait() {
        let semaphore = DispatchSemaphore(value: 0)
        lock.withLock {
            started = true
            waitSemaphore = semaphore
            if let waiter = startWaiter {
                waiter.resume()
                startWaiter = nil
            }
        }
        semaphore.wait()
    }

    /// Suspends the test task until the blocked decode has been entered.
    func waitUntilStarted() async {
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            let alreadyStarted: Bool = lock.withLock {
                if started { return true }
                startWaiter = continuation
                return false
            }
            if alreadyStarted { continuation.resume() }
        }
    }

    func release() {
        lock.withLock {
            waitSemaphore?.signal()
            waitSemaphore = nil
        }
    }
}

/// Claims exactly one decode attempt so the test can block only the first.
private final class FirstUseFlag: @unchecked Sendable {
    private let lock = NSLock()
    private var claimed = false

    func claim() -> Bool {
        lock.withLock {
            guard !claimed else { return false }
            claimed = true
            return true
        }
    }
}

/// Small synthetic JPEG so the pipeline decodes real bytes, matching
/// `ImagePipelineTests` without sharing its private fixture.
private struct ImageFixture {
    let directory: URL
    let url: URL

    init(width: Int, height: Int) throws {
        directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("ImageLightboxModelTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        url = directory.appendingPathComponent("fixture.jpg")

        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        let renderer = UIGraphicsImageRenderer(
            size: CGSize(width: width, height: height),
            format: format
        )
        let image = renderer.image { context in
            UIColor.systemTeal.setFill()
            context.fill(CGRect(x: 0, y: 0, width: width, height: height))
        }
        let data = try #require(image.jpegData(compressionQuality: 0.8))
        try data.write(to: url)
    }

    func remove() {
        try? FileManager.default.removeItem(at: directory)
    }
}
