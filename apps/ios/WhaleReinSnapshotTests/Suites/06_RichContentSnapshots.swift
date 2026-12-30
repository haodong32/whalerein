// Bucket `06-rich-content`: StreamMarkdown render primitives plus attachment
// cards and the attachment preview sheet.
//
// One snapshot per test method; several component-grouped classes so a single
// component can be re-recorded/verified in seconds with
// `--only RichContentCodeBlockSnapshots`. Documents are pre-parsed fixtures
// (see `Support/Fixtures_06RichContent.swift`) and rendered through the
// document-override entry point, so the render is synchronous and deterministic.
//
// States that need host interaction (tapping Copy, expanding a disclosure,
// driving an attachment download through `AppStateBridge`) are not reachable
// from a plain view instantiation; they are listed as gaps in the bucket report.

import SwiftUI
import WhaleReinMobile
import XCTest

@testable import WhaleRein

// MARK: - StreamMarkdown blocks: headings, inline, lists, quote, alerts

@MainActor
final class RichContentMarkdownPrimitivesSnapshots: XCTestCase {
    func test_headingLevels() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.headings),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-headings",
            state: "levels-1-6",
            canvas: RichContentFixtures.headingsCanvas
        )
    }

    func test_inlineStylesAndFootnoteReference() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.inlineStyles),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-inline",
            state: "paragraph-and-inline-styles",
            canvas: RichContentFixtures.inlineCanvas
        )
    }

    func test_lists() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.lists),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-lists",
            state: "ordered-unordered-nested-task",
            canvas: RichContentFixtures.listsCanvas
        )
    }

    func test_quote() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.quote),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-quote",
            state: "plain-and-nested",
            canvas: RichContentFixtures.quoteCanvas
        )
    }

    func test_githubAlerts() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.alerts),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-alerts",
            state: "github-five-kinds",
            canvas: RichContentFixtures.alertsCanvas
        )
    }
}

// MARK: - Code block states

@MainActor
final class RichContentCodeBlockSnapshots: XCTestCase {
    func test_syntaxHighlight() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.codeSyntax),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-code-block",
            state: "swift-syntax-highlight",
            canvas: RichContentFixtures.codeCanvas
        )
    }

    func test_syntaxHighlight_dark() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.codeSyntax),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-code-block",
            state: "swift-syntax-highlight",
            variant: .dark,
            canvas: RichContentFixtures.codeCanvas
        )
    }

    func test_diffHighlight() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.codeDiff),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-code-block",
            state: "diff-highlight",
            canvas: RichContentFixtures.diffCanvas
        )
    }

    func test_streamingUnclosed() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.codeStreaming, streaming: true),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-code-block",
            state: "streaming-unclosed",
            canvas: RichContentFixtures.streamingCodeCanvas
        )
    }

    func test_longLine() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.codeLongLine),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-code-block",
            state: "long-line-scroll",
            canvas: RichContentFixtures.longLineCanvas
        )
    }

    func test_foldedLongBlock() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.codeFolded),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-code-block",
            state: "folded-long-block",
            canvas: RichContentFixtures.foldedCodeCanvas
        )
    }
}

// MARK: - Tables, math, details and footnotes

@MainActor
final class RichContentTableMathDetailsSnapshots: XCTestCase {
    func test_tableColumnAlignment() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.tableAligned),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-table",
            state: "column-alignment",
            canvas: RichContentFixtures.tableCanvas
        )
    }

    func test_tableWideMultiColumn() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.tableWide),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-table",
            state: "wide-multi-column",
            canvas: RichContentFixtures.wideTableCanvas
        )
    }

    func test_mathBlockValidLatex() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.mathValid),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-math-block",
            state: "valid-latex",
            canvas: RichContentFixtures.mathCanvas
        )
    }

    func test_mathBlockStreamingUnclosed() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.mathStreaming, streaming: true),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-math-block",
            state: "streaming-unclosed",
            canvas: RichContentFixtures.compactMathCanvas
        )
    }

    func test_mathBlockInvalidLatexFallback() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.mathInvalid),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-math-block",
            state: "invalid-latex-fallback",
            canvas: RichContentFixtures.compactMathCanvas
        )
    }

    func test_detailsBlockCollapsed() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.details),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-details-block",
            state: "collapsed",
            canvas: RichContentFixtures.detailsCanvas
        )
    }

    func test_footnoteBlock() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.footnote),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-footnote-block",
            state: "definition",
            canvas: RichContentFixtures.footnoteCanvas
        )
    }
}

// MARK: - Mixed article: light, dark and accessibility-large font samples

@MainActor
final class RichContentArticleSnapshots: XCTestCase {
    func test_mixedArticle() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.article),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-article",
            state: "mixed-article",
            canvas: RichContentFixtures.articleCanvas
        )
    }

    func test_mixedArticle_dark() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.article),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-article",
            state: "mixed-article",
            variant: .dark,
            canvas: RichContentFixtures.articleCanvas
        )
    }

    func test_mixedArticle_largeFont() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.article),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-article",
            state: "mixed-article",
            variant: .largeFont,
            canvas: RichContentFixtures.articleCanvas
        )
    }
}

// MARK: - Full-screen image viewer

@MainActor
final class RichContentImageLightboxSnapshots: XCTestCase {
    func test_singleImage() async throws {
        let url = try InlineImageFixtures.imageURL("lightbox-single")
        await InlineImageFixtures.prewarmAnyScale([(url, 300)])
        assertSnapshotView(
            ImageLightboxFixtures.surface([url]),
            bucket: .richContent,
            kind: .screen,
            component: "image-lightbox",
            state: "single-image",
            canvas: ImageLightboxFixtures.canvas,
            settle: .async(seconds: 0.6)
        )
    }

    func test_pagedSecondImage() async throws {
        let first = try InlineImageFixtures.imageURL("lightbox-page-1")
        let second = try InlineImageFixtures.imageURL("lightbox-page-2")
        await InlineImageFixtures.prewarmAnyScale([(first, 300), (second, 300)])
        assertSnapshotView(
            ImageLightboxFixtures.surface([first, second], initialIndex: 1),
            bucket: .richContent,
            kind: .screen,
            component: "image-lightbox",
            state: "paged-second",
            canvas: ImageLightboxFixtures.canvas,
            settle: .async(seconds: 0.6)
        )
    }
}

// MARK: - Markdown image references: chips instead of silent fetches

@MainActor
final class RichContentMarkdownImageSnapshots: XCTestCase {
    func test_imageReferenceChips() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.imageReferences),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-image-chips",
            state: "external-local-relative",
            canvas: RichContentFixtures.imageChipsCanvas
        )
    }

    func test_imageReferenceChips_dark() {
        assertSnapshotView(
            RichContentFixtures.markdownSurface(RichContentFixtures.imageReferences),
            bucket: .richContent,
            kind: .component,
            component: "stream-markdown-image-chips",
            state: "external-local-relative",
            variant: .dark,
            canvas: RichContentFixtures.imageChipsCanvas
        )
    }
}

// MARK: - Attachments: card and preview sheet

@MainActor
final class RichContentAttachmentSnapshots: XCTestCase {
    func test_attachmentCardNotDownloaded() {
        assertSnapshotView(
            RichContentFixtures.attachmentCard(available: true),
            bucket: .richContent,
            kind: .component,
            component: "attachment-card",
            state: "not-downloaded",
            canvas: RichContentFixtures.attachmentCardCanvas
        )
    }

    func test_attachmentCardUnavailable() {
        assertSnapshotView(
            RichContentFixtures.attachmentCard(available: false),
            bucket: .richContent,
            kind: .component,
            component: "attachment-card",
            state: "unavailable",
            canvas: RichContentFixtures.attachmentCardCanvas
        )
    }

    private func previewBackground() -> some View {
        NavigationStack {
            Color(uiColor: .systemBackground)
                .navigationTitle("Conversation")
                .navigationBarTitleDisplayMode(.inline)
        }
    }

    func test_previewSheetLoading() {
        assertSnapshotSheet(
            background: previewBackground(),
            sheet: RichContentFixtures.previewSheet(
                name: "release-notes.md",
                mediaType: "text/markdown",
                isMarkdown: true,
                loader: RichContentFixtures.previewLoader.loading
            ),
            detent: .medium,
            bucket: .richContent,
            component: "attachment-preview-sheet",
            state: "loading",
            settle: .async(seconds: 0.2)
        )
    }

    func test_previewSheetMarkdown() {
        RichContentFixtures.warmPreviewMarkdownCache()
        assertSnapshotSheet(
            background: previewBackground(),
            sheet: RichContentFixtures.previewSheet(
                name: "release-notes.md",
                mediaType: "text/markdown",
                isMarkdown: true,
                loader: RichContentFixtures.previewLoader.text(RichContentFixtures.previewMarkdown)
            ),
            detent: .medium,
            bucket: .richContent,
            component: "attachment-preview-sheet",
            state: "markdown-preview",
            settle: .async(seconds: 0.3)
        )
    }

    func test_previewSheetCodeHighlight() {
        assertSnapshotSheet(
            background: previewBackground(),
            sheet: RichContentFixtures.previewSheet(
                name: "parser.swift",
                mediaType: "text/swift",
                isMarkdown: false,
                loader: RichContentFixtures.previewLoader.text(RichContentFixtures.previewCode)
            ),
            detent: .medium,
            bucket: .richContent,
            component: "attachment-preview-sheet",
            state: "code-highlight",
            settle: .async(seconds: 0.3)
        )
    }

    func test_previewSheetTooLarge() {
        assertSnapshotSheet(
            background: previewBackground(),
            sheet: RichContentFixtures.previewSheet(
                name: "oversized.log",
                mediaType: "text/plain",
                isMarkdown: false,
                loader: RichContentFixtures.previewLoader.tooLarge
            ),
            detent: .medium,
            bucket: .richContent,
            component: "attachment-preview-sheet",
            state: "too-large",
            settle: .async(seconds: 0.3)
        )
    }

    func test_previewSheetUnavailable() {
        assertSnapshotSheet(
            background: previewBackground(),
            sheet: RichContentFixtures.previewSheet(
                name: "detached.txt",
                mediaType: "text/plain",
                isMarkdown: false,
                loader: RichContentFixtures.previewLoader.unavailable
            ),
            detent: .medium,
            bucket: .richContent,
            component: "attachment-preview-sheet",
            state: "unavailable",
            settle: .async(seconds: 0.3)
        )
    }
}

// MARK: - Inline images inside message rows

@MainActor
final class RichContentInlineImageSnapshots: XCTestCase {
    private let singleCanvas = CGSize(width: 393, height: 232)
    private let galleryTwoCanvas = CGSize(width: 393, height: 192)
    private let galleryThreeCanvas = CGSize(width: 393, height: 252)
    private let galleryOverflowCanvas = CGSize(width: 393, height: 272)
    private let userBubbleCanvas = CGSize(width: 393, height: 330)

    private func loadedAttachment(reference: String) throws -> (InlineImageAttachment, URL) {
        let url = try InlineImageFixtures.imageURL(reference)
        let attachment = InlineImageFixtures.attachment(
            reference: reference,
            localPath: url.path
        )
        return (attachment, url)
    }

    func test_loadedSingleImage() async throws {
        let (attachment, url) = try loadedAttachment(reference: "inline-loaded")
        await InlineImageFixtures.prewarmAnyScale([(url, 300)])
        assertSnapshotView(
            InlineImageFixtures.inlineSurface(
                state: .loaded(url),
                attachment: attachment
            ),
            bucket: .richContent,
            kind: .component,
            component: "inline-image",
            state: "loaded",
            canvas: singleCanvas,
            settle: .async(seconds: 0.3)
        )
    }

    func test_loadedSingleImage_dark() async throws {
        let (attachment, url) = try loadedAttachment(reference: "inline-loaded-dark")
        await InlineImageFixtures.prewarmAnyScale([(url, 300)])
        assertSnapshotView(
            InlineImageFixtures.inlineSurface(
                state: .loaded(url),
                attachment: attachment
            ),
            bucket: .richContent,
            kind: .component,
            component: "inline-image",
            state: "loaded",
            variant: .dark,
            canvas: singleCanvas,
            settle: .async(seconds: 0.3)
        )
    }

    func test_loadingPlaceholder() {
        let attachment = InlineImageFixtures.attachment(reference: "inline-loading")
        assertSnapshotView(
            InlineImageFixtures.inlineSurface(
                state: .downloading(progress: 0.4),
                attachment: attachment
            ),
            bucket: .richContent,
            kind: .component,
            component: "inline-image",
            state: "loading",
            canvas: singleCanvas
        )
    }

    func test_needsManualDownloadCapsule() {
        let attachment = InlineImageFixtures.attachment(reference: "inline-manual")
        assertSnapshotView(
            InlineImageFixtures.inlineSurface(
                state: .needsManualDownload(size: 2_400_000),
                attachment: attachment
            ),
            bucket: .richContent,
            kind: .component,
            component: "inline-image",
            state: "needs-manual",
            canvas: singleCanvas
        )
    }

    func test_failedRetryCapsule() {
        let attachment = InlineImageFixtures.attachment(reference: "inline-failed")
        assertSnapshotView(
            InlineImageFixtures.inlineSurface(state: .failed, attachment: attachment),
            bucket: .richContent,
            kind: .component,
            component: "inline-image",
            state: "failed",
            canvas: singleCanvas
        )
    }

    func test_unavailablePlaceholder() {
        let attachment = InlineImageFixtures.attachment(
            reference: "inline-unavailable",
            available: false
        )
        assertSnapshotView(
            InlineImageFixtures.inlineSurface(state: .unavailable, attachment: attachment),
            bucket: .richContent,
            kind: .component,
            component: "inline-image",
            state: "unavailable",
            canvas: singleCanvas
        )
    }

    func test_userBubbleWithImage() async throws {
        let url = try InlineImageFixtures.imageURL("user-bubble-inline")
        await InlineImageFixtures.prewarmAnyScale([
            (url, 300),
            (url, InlineImageThumbnailStrip.thumbnailSize),
        ])
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            InlineImageFixtures.userBubbleSurface(imageURL: url, bridge: bridge),
            bucket: .richContent,
            kind: .component,
            component: "inline-image",
            state: "user-bubble",
            canvas: userBubbleCanvas,
            settle: .async(seconds: 0.3)
        )
    }

    func test_userBubbleWithMixedImages() async throws {
        let first = try InlineImageFixtures.imageURL("user-mixed-a")
        let second = try InlineImageFixtures.imageURL("user-mixed-b")
        let frames = InlineImageGalleryLayout.cellFrames(count: 2)
        await InlineImageFixtures.prewarmAnyScale(
            [
                (first, frames[0].width),
                (second, frames[1].width),
                (first, InlineImageThumbnailStrip.thumbnailSize),
                (second, InlineImageThumbnailStrip.thumbnailSize),
            ]
        )
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            InlineImageFixtures.userBubbleMixedSurface(
                imageURLs: [first, second],
                bridge: bridge
            ),
            bucket: .richContent,
            kind: .component,
            component: "inline-image",
            state: "user-bubble-mixed",
            canvas: CGSize(width: 393, height: 380),
            settle: .async(seconds: 0.3)
        )
    }

    func test_userBubbleWithOverflowingImages() async throws {
        let references = (0..<5).map { "user-overflow-\($0)" }
        var urls: [URL] = []
        for reference in references {
            urls.append(try InlineImageFixtures.imageURL(reference))
        }
        await InlineImageFixtures.prewarmAnyScale(
            urls.map { ($0, InlineImageThumbnailStrip.thumbnailSize) }
        )
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            InlineImageFixtures.userBubbleMixedSurface(
                imageURLs: urls,
                bridge: bridge
            ),
            bucket: .richContent,
            kind: .component,
            component: "inline-image",
            state: "user-bubble-overflow",
            canvas: CGSize(width: 393, height: 300),
            settle: .async(seconds: 0.3)
        )
    }

    func test_userMessageWithImagesOnly() async throws {
        let first = try InlineImageFixtures.imageURL("user-images-only-a")
        let second = try InlineImageFixtures.imageURL("user-images-only-b")
        let frames = InlineImageGalleryLayout.cellFrames(count: 2)
        await InlineImageFixtures.prewarmAnyScale(
            [(first, frames[0].width), (second, frames[1].width)]
        )
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            InlineImageFixtures.userImagesOnlySurface(
                imageURLs: [first, second],
                bridge: bridge
            ),
            bucket: .richContent,
            kind: .component,
            component: "inline-image",
            state: "user-images-only",
            canvas: CGSize(width: 393, height: 260),
            settle: .async(seconds: 0.3)
        )
    }

    // MARK: - Galleries

    private func galleryPayloads(_ references: [String]) throws -> (payloads: [BlockPayload], fittings: [(URL, CGFloat)]) {
        var payloads: [BlockPayload] = []
        var urls: [(String, URL)] = []
        for reference in references {
            let url = try InlineImageFixtures.imageURL(reference)
            payloads.append(InlineImageFixtures.payload(reference: reference, localPath: url.path))
            urls.append((reference, url))
        }
        let frames = InlineImageGalleryLayout.cellFrames(count: references.count)
        let fittings = zip(urls, frames).map { entry, frame in (entry.1, frame.width) }
        return (payloads, fittings)
    }

    func test_galleryNarrowWidth() async throws {
        let made = try galleryPayloads(["gallery-narrow-a", "gallery-narrow-b"])
        // gallerySurface pads the canvas by 16 on each side, so the gallery
        // itself receives 248pt and computes its cells from that width.
        let narrowFrames = InlineImageGalleryLayout.cellFrames(
            count: 2,
            totalWidth: 280 - 32
        )
        await InlineImageFixtures.prewarmAnyScale(
            zip(made.fittings.map(\.0), narrowFrames).map { ($0, $1.width) }
        )
        assertSnapshotView(
            InlineImageFixtures.gallerySurface(
                payloads: made.payloads,
                bridge: try ConversationFixtures.makeBridge()
            ),
            bucket: .richContent,
            kind: .component,
            component: "inline-image-gallery",
            state: "two-narrow",
            canvas: CGSize(width: 280, height: 220)
        )
    }

    func test_galleryTwo() async throws {
        let made = try galleryPayloads(["gallery-two-a", "gallery-two-b"])
        await InlineImageFixtures.prewarmAnyScale(made.fittings)
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            InlineImageFixtures.gallerySurface(payloads: made.payloads, bridge: bridge),
            bucket: .richContent,
            kind: .component,
            component: "inline-image-gallery",
            state: "two",
            canvas: galleryTwoCanvas,
            settle: .async(seconds: 0.3)
        )
    }

    func test_galleryTwo_dark() async throws {
        let made = try galleryPayloads(["gallery-two-dark-a", "gallery-two-dark-b"])
        await InlineImageFixtures.prewarmAnyScale(made.fittings)
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            InlineImageFixtures.gallerySurface(payloads: made.payloads, bridge: bridge),
            bucket: .richContent,
            kind: .component,
            component: "inline-image-gallery",
            state: "two",
            variant: .dark,
            canvas: galleryTwoCanvas,
            settle: .async(seconds: 0.3)
        )
    }

    func test_galleryThree() async throws {
        let made = try galleryPayloads(["gallery-three-a", "gallery-three-b", "gallery-three-c"])
        await InlineImageFixtures.prewarmAnyScale(made.fittings)
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            InlineImageFixtures.gallerySurface(payloads: made.payloads, bridge: bridge),
            bucket: .richContent,
            kind: .component,
            component: "inline-image-gallery",
            state: "three",
            canvas: galleryThreeCanvas,
            settle: .async(seconds: 0.3)
        )
    }

    func test_galleryOverflow() async throws {
        let made = try galleryPayloads([
            "gallery-many-a", "gallery-many-b", "gallery-many-c",
            "gallery-many-d", "gallery-many-e",
        ])
        await InlineImageFixtures.prewarmAnyScale(made.fittings)
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            InlineImageFixtures.gallerySurface(payloads: made.payloads, bridge: bridge),
            bucket: .richContent,
            kind: .component,
            component: "inline-image-gallery",
            state: "overflow",
            canvas: galleryOverflowCanvas,
            settle: .async(seconds: 0.3)
        )
    }
}

// MARK: - Tool-result attachments inside expanded tool details

@MainActor
final class RichContentToolAttachmentSnapshots: XCTestCase {
    private let canvas = CGSize(width: 393, height: 260)

    func test_toolResultAttachments() async throws {
        let imageURL = try InlineImageFixtures.imageURL("tool-attachment-image")
        _ = try InlineImageFixtures.fileURL("trace.pdf")
        await InlineImageFixtures.prewarmAnyScale([(imageURL, 48)])
        assertSnapshotView(
            InlineImageFixtures.toolAttachmentsSurface(
                imageURL: imageURL,
                fileURL: try InlineImageFixtures.fileURL("trace.pdf")
            ),
            bucket: .richContent,
            kind: .component,
            component: "tool-result-attachments",
            state: "expanded",
            canvas: canvas,
            settle: .async(seconds: 0.3)
        )
    }

    func test_toolResultAttachments_dark() async throws {
        let imageURL = try InlineImageFixtures.imageURL("tool-attachment-image-dark")
        _ = try InlineImageFixtures.fileURL("trace.pdf")
        await InlineImageFixtures.prewarmAnyScale([(imageURL, 48)])
        assertSnapshotView(
            InlineImageFixtures.toolAttachmentsSurface(
                imageURL: imageURL,
                fileURL: try InlineImageFixtures.fileURL("trace.pdf")
            ),
            bucket: .richContent,
            kind: .component,
            component: "tool-result-attachments",
            state: "expanded",
            variant: .dark,
            canvas: canvas,
            settle: .async(seconds: 0.3)
        )
    }
}
