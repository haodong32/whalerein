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
