// Fixtures for bucket `06-rich-content`: deterministic StreamMarkdown documents
// plus attachment cards and the attachment preview sheet.
//
// Owned by the `06-rich-content` bucket agent. Every document is a static,
// synthetic string: no user content, no secrets and no network fetches (remote
// images render their alt text only). Documents are parsed eagerly with the
// Rust engine so `StreamMarkdownView(document:)` renders synchronously on the
// first frame and the snapshot never races the asynchronous parse path.
//
// The harness owns locale/timezone/clock/traits; this file only supplies view
// inputs and canvas sizes.

import Foundation
import SwiftUI
import UIKit
import WhaleReinMobile
import XCTest

@testable import WhaleRein

enum RichContentFixtures {
    // MARK: - Configuration

    /// Shared renderer configuration: SwiftMath for formula states, English
    /// default copy, no clipboard side effects. Parsing is fully enabled so a
    /// single configuration covers every primitive in this bucket.
    static let configuration: StreamMarkdownConfiguration = {
        var configuration = StreamMarkdownConfiguration()
        configuration.mathRenderer = SwiftMathRenderer.shared
        return configuration
    }()

    // MARK: - Documents

    static func committedDocument(_ text: String) -> MarkdownDocument {
        StreamMarkdownEngine.parse(text, options: configuration.options(streaming: false))
    }

    static func streamingDocument(_ text: String) -> MarkdownDocument {
        StreamMarkdownEngine.parse(text, options: configuration.options(streaming: true))
    }

    /// Renders one pre-parsed document. `isStreaming` only changes the flag the
    /// view records; the document override wins regardless.
    static func markdownSurface(_ text: String, streaming: Bool = false) -> some View {
        let document = streaming ? streamingDocument(text) : committedDocument(text)
        return StreamMarkdownView(
            document: document,
            isStreaming: streaming,
            theme: .system,
            configuration: configuration
        )
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    // MARK: - Canvases

    static let headingsCanvas = CGSize(width: 393, height: 330)
    static let inlineCanvas = CGSize(width: 393, height: 330)
    static let listsCanvas = CGSize(width: 393, height: 360)
    static let quoteCanvas = CGSize(width: 393, height: 150)
    static let alertsCanvas = CGSize(width: 393, height: 460)
    static let codeCanvas = CGSize(width: 393, height: 260)
    static let diffCanvas = CGSize(width: 393, height: 330)
    static let streamingCodeCanvas = CGSize(width: 393, height: 250)
    static let longLineCanvas = CGSize(width: 393, height: 220)
    static let foldedCodeCanvas = CGSize(width: 393, height: 570)
    static let tableCanvas = CGSize(width: 393, height: 250)
    static let wideTableCanvas = CGSize(width: 393, height: 280)
    static let mathCanvas = CGSize(width: 393, height: 190)
    static let compactMathCanvas = CGSize(width: 393, height: 170)
    static let detailsCanvas = CGSize(width: 393, height: 160)
    static let footnoteCanvas = CGSize(width: 393, height: 210)
    static let articleCanvas = CGSize(width: 393, height: 700)
    static let imageChipsCanvas = CGSize(width: 393, height: 240)
    static let attachmentCardCanvas = CGSize(width: 393, height: 130)
    static let previewSheetCanvas = CGSize(width: 393, height: 560)

    // MARK: - StreamMarkdown text samples

    /// H1–H6 in one document, so a single snapshot proves every heading level.
    static let headings = """
        # Heading level one

        ## Heading level two

        ### Heading level three

        #### Heading level four

        ##### Heading level five

        ###### Heading level six
        """

    /// Paragraph and inline styles: bold, italic, strikethrough, inline code,
    /// link, inline formula, image alt placeholder and a footnote reference.
    static let inlineStyles = """
        A paragraph exercising **bold text**, *italic text*, ~~struck text~~ and \
        `inline code` together with a [documentation link](https://example.com/docs).

        An image placeholder ![architecture diagram](https://example.com/diagram.png) \
        and an inline formula $E = mc^2$ share this line with a footnote reference[^fixture-note].

        [^fixture-note]: Inline fixture footnote definition.
        """

    /// Ordered, unordered, nested and task lists.
    static let lists = """
        1. Ordered item one
        2. Ordered item two with **emphasis**
           - Nested bullet below item two
             - Deeper bullet level three
        3. Ordered item three

        - Unordered item one
        - Unordered item two
          - Nested unordered item

        - [x] Completed task
        - [ ] Pending task
          - [x] Nested completed task
        """

    /// A plain quote and a nested quote, with no GitHub alert kind.
    static let quote = """
        > A plain block quote with **emphasis** and an `inline code` span.
        >
        > > A nested quote inside the quote.
        """

    /// All five GitHub alerts, in the order GitHub documented them.
    static let alerts = """
        > [!NOTE]
        > An informational note about the release.

        > [!TIP]
        > A helpful tip for the reviewer.

        > [!IMPORTANT]
        > Something important to keep in mind.

        > [!WARNING]
        > Something to be careful about.

        > [!CAUTION]
        > Something to avoid.
        """

    /// Swift syntax highlighting with line numbers and the copy control.
    static let codeSyntax = """
        ```swift
        struct SnapshotRequest {
            let component: String
            let state: String
        }

        func render(_ request: SnapshotRequest) -> String {
            "\\(request.component)/\\(request.state)"
        }
        ```
        """

    /// A unified diff: added, removed, hunk and context lines.
    static let codeDiff = """
        ```diff
        @@ -12,7 +12,9 @@ struct StreamMarkdownView {
        -    let document: MarkdownDocument
        +    let document: MarkdownDocument
        +    let isStreaming: Bool
             let configuration: StreamMarkdownConfiguration
        -    let theme: StreamMarkdownTheme
        +    let theme: StreamMarkdownTheme = .system
         }
        ```
        """

    /// An unclosed fence parsed with `streaming: true`, so the IR reports
    /// `isClosed == false` and the header shows the in-progress state.
    static let codeStreaming = """
        ```python
        def summarize(values: list[int]) -> int:
            total = 0
            for value in values:
                total += value
            return total
        """

    /// A single very long line: the scroll body keeps the gutter aligned while
    /// the text overflows horizontally.
    static let codeLongLine = """
        ```swift
        let fixtureSummary = "The quick brown fox jumps over the lazy dog while the snapshot harness pumps the main run loop, lays out the hosting controller and rasterises the transcript surface at two times the display scale so every inline run keeps its exact typographic position across machines and runs."
        ```
        """

    /// More lines than `foldCodeLineThreshold` (25), so the block starts folded
    /// and shows the "Show all N lines" footer.
    static let codeFolded: String = {
        var lines = ["```swift"]
        for index in 1...40 {
            lines.append("let streamedValue\(index) = \(index) * 3")
        }
        lines.append("```")
        return lines.joined(separator: "\n")
    }()

    /// Left/center/right column alignment in one table.
    static let tableAligned = """
        | Component | State | Images |
        | :--- | :---: | ---: |
        | markdown | heading | 6 |
        | code block | folded | 40 |
        | math block | valid | 2 |
        """

    /// Seven columns with long header cells: wider than the phone canvas, so
    /// the table falls back to its horizontal scroll body.
    static let tableWide = """
        | Bucket | Kind | Component | State | Variant | Status | Reference |
        | --- | --- | --- | --- | --- | --- | --- |
        | 06-rich-content | component | stream-markdown-code-block | swift-syntax-highlight | iphone_light | matched | golden |
        | 06-rich-content | component | stream-markdown-table | wide-multi-column | iphone_light | matched | golden |
        | 06-rich-content | component | attachment-card | not-downloaded | iphone_light | matched | golden |
        """

    /// A valid closed `$$` formula rendered through SwiftMath.
    static let mathValid = #"""
        $$
        \int_0^1 x^2 \, dx = \frac{1}{3}
        $$
        """#

    /// An unclosed `$$` fence parsed as a streaming document, so the block
    /// degrades to the monospaced LaTeX source.
    static let mathStreaming = #"""
        $$
        \sum_{i=1}^{n} i = \frac{n(n+1)}{2}
        """#

    /// A closed formula whose LaTeX the typesetter rejects; the block must fall
    /// back to source text instead of a blank view.
    static let mathInvalid = #"""
        $$
        \notacommand{1}{\frac{}{}}
        $$
        """#

    /// Collapsed `<details>` disclosure with a summary and nested content.
    static let details = """
        <details>
        <summary>Collapsible detail</summary>

        A paragraph inside the disclosure with `code` and a list.

        - detail bullet one
        - detail bullet two

        </details>
        """

    /// A footnote reference in a paragraph plus its definition block.
    static let footnote = """
        A committed paragraph carrying a footnote reference[^fixture-footnote] mid-sentence.

        [^fixture-footnote]: The footnote definition paragraph rendered where the author placed it.
        """

    /// Mixed article used for the dark and large-font variants.
    /// Image references only: a paragraph made of image references renders as
    /// link/route chips, never as a silent fetch.
    static let imageReferences = """
        ![architecture diagram](https://example.com/diagram.png)

        ![local golden](/tmp/whalerein-snapshot-fixtures/golden.png)

        ![relative reference](docs/screenshot.png)
        """

    static let article = """
        ## Snapshot article

        A committed paragraph with **bold**, *italic*, `inline code` and a \
        [link](https://example.com/docs) renders as one text run.

        - first list item
        - second list item with more text
          - nested list item

        > A short quote closes the article.
        """

    // MARK: - Attachment fixtures

    static let attachmentName = "release-checklist.pdf"
    static let attachmentSize: UInt64 = 48_000
    static let attachmentRef = "att-fixture-1"

    /// The attachment card uses no bridge in these snapshots: the transfer
    /// states that require a live `AttachmentsSnapshot` are reported as gaps.
    static func attachmentCard(available: Bool) -> some View {
        AttachmentBlockView(
            bridge: nil,
            mediaType: "application/pdf",
            name: attachmentName,
            size: attachmentSize,
            available: available,
            attachmentRef: attachmentRef,
            hostId: SnapshotFixtures.sampleHostId,
            sessionId: SnapshotFixtures.sampleSessionId
        )
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    // MARK: - Attachment preview sheet

    /// A deterministic, guaranteed-missing URL: the sheet's share control is
    /// hidden for every preview state, and the injected loader owns the content.
    static let previewURL = URL(
        fileURLWithPath: "/tmp/whalerein-snapshot-fixtures/attachment-preview", isDirectory: false
    )

    static let previewMarkdown = """
        ## Release notes

        The snapshot suite now covers **StreamMarkdown** primitives and attachment \
        cards. Review the golden images before merging.

        - markdown
        - code block
        - table
        """

    static let previewCode = """
        struct PreviewFixture {
            let name: String
            let mediaType: String
        }

        let fixture = PreviewFixture(name: "parser.swift", mediaType: "text/swift")
        print(fixture.name)
        """

    static let previewLoader = PreviewLoader()

    final class PreviewLoader {
        func text(_ value: String) -> @Sendable (URL) async -> AttachmentPreviewText {
            { _ in .text(value) }
        }

        var tooLarge: @Sendable (URL) async -> AttachmentPreviewText {
            { _ in .tooLarge }
        }

        var unavailable: @Sendable (URL) async -> AttachmentPreviewText {
            { _ in .unavailable }
        }

        /// Never resolves within the snapshot's settle window, so the sheet stays
        /// in its loading state. The long sleep is cancelled when the view goes
        /// away after the render.
        var loading: @Sendable (URL) async -> AttachmentPreviewText {
            { _ in
                try? await Task.sleep(nanoseconds: 600_000_000_000)
                return .unavailable
            }
        }
    }

    /// Pre-parses the markdown preview body so `MarkdownView` inside the sheet
    /// hits the committed-document cache and paints on the first frame.
    static func warmPreviewMarkdownCache() {
        _ = StreamMarkdownEngine.parse(previewMarkdown, options: defaultMarkdownParseOptions())
    }

    static func previewSheet(
        name: String,
        mediaType: String,
        isMarkdown: Bool,
        loader: @escaping @Sendable (URL) async -> AttachmentPreviewText
    ) -> some View {
        AttachmentPreviewSheet(
            url: previewURL,
            name: name,
            mediaType: mediaType,
            isMarkdown: isMarkdown,
            loader: loader
        )
    }
}

// MARK: - Inline image and tool-attachment fixtures

/// Deterministic local image fixtures for the inline-image and tool-result
/// components. The suite never decodes with UIImage itself: it only writes a
/// PNG the view loads through `ImagePipeline`, and prewarms that pipeline so
/// the render is synchronous and stable.
enum InlineImageFixtures {
    static let directory = FileManager.default.temporaryDirectory
        .appendingPathComponent("whalerein-inline-image-fixtures", isDirectory: true)

    static let pixelWidth: UInt32 = 1_200
    static let pixelHeight: UInt32 = 800

    static func attachment(
        reference: String,
        localPath: String? = nil,
        width: UInt32 = pixelWidth,
        height: UInt32 = pixelHeight,
        available: Bool = true,
        cacheKey: String? = nil,
        mediaType: String = "image/png",
        name: String = "inline-fixture.png",
        size: UInt64 = 240_000
    ) -> InlineImageAttachment {
        InlineImageAttachment(
            mediaType: mediaType,
            name: name,
            size: size,
            available: available,
            reference: reference,
            cacheKey: cacheKey ?? "cache-\(reference)",
            width: width,
            height: height,
            localPath: localPath
        )
    }

    static func payload(
        reference: String,
        localPath: String? = nil,
        width: UInt32 = pixelWidth,
        height: UInt32 = pixelHeight,
        available: Bool = true
    ) -> BlockPayload {
        .attachment(
            mediaType: "image/png",
            name: "\(reference).png",
            size: 240_000,
            available: available,
            reference: reference,
            cacheKey: "cache-\(reference)",
            width: width,
            height: height,
            localPath: localPath
        )
    }

    static func imageURL(_ name: String) throws -> URL {
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let url = directory.appendingPathComponent("\(name).png")
        // Rewrite every run so a stale or partially written fixture can never
        // change what the golden captures.
        try? FileManager.default.removeItem(at: url)

        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        let renderer = UIGraphicsImageRenderer(
            size: CGSize(width: Int(pixelWidth), height: Int(pixelHeight)),
            format: format
        )
        let image = renderer.image { context in
            UIColor.systemTeal.setFill()
            context.fill(CGRect(x: 0, y: 0, width: CGFloat(pixelWidth), height: CGFloat(pixelHeight)))
            UIColor.systemIndigo.setFill()
            context.fill(CGRect(
                x: 0,
                y: CGFloat(pixelHeight) * 0.62,
                width: CGFloat(pixelWidth),
                height: CGFloat(pixelHeight) * 0.38
            ))
            UIColor.white.setFill()
            context.fill(CGRect(x: 48, y: 48, width: 240, height: 40))
        }
        let data = try XCTUnwrap(image.pngData())
        try data.write(to: url, options: .atomic)
        return url
    }

    static func fileURL(_ name: String) throws -> URL {
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let url = directory.appendingPathComponent(name)
        if !FileManager.default.fileExists(atPath: url.path) {
            try Data("fixture file bytes".utf8).write(to: url)
        }
        return url
    }

    /// Prewarms the pipeline at the exact fittings the views request, so the
    /// synchronous cache lookup paints the image on the first rendered frame.
    static func prewarm(_ fittings: [(URL, CGFloat)], scale: CGFloat = 2) async {
        for (url, fitting) in fittings {
            _ = await ImagePipeline.shared.displayImage(at: url, fitting: fitting, scale: scale)
        }
    }

    /// The snapshot host can surface `displayScale` 1 or 2 depending on the
    /// hosting path, so warm every scale the renderer may request.
    static func prewarmAnyScale(_ fittings: [(URL, CGFloat)]) async {
        for scale in [CGFloat(1), 2, 3] {
            await prewarm(fittings, scale: scale)
        }
    }

    static func inlineSurface(
        state: InlineImageState,
        attachment: InlineImageAttachment,
        embeddedInBubble: Bool = false
    ) -> some View {
        InlineImageAttachmentContent(
            state: state,
            attachment: attachment,
            frame: InlineImageAttachmentModel.frame(for: attachment),
            embeddedInBubble: embeddedInBubble
        )
        .padding(16)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    static func gallerySurface(
        payloads: [BlockPayload],
        bridge: AppStateBridge
    ) -> some View {
        InlineImageGalleryView(
            bridge: bridge,
            payloads: payloads,
            hostId: SnapshotFixtures.sampleHostId,
            sessionId: SnapshotFixtures.sampleSessionId
        )
        .padding(16)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    static func userBubbleSurface(
        imageURL: URL,
        bridge: AppStateBridge
    ) -> some View {
        let attachment = payload(
            reference: "user-inline-image",
            localPath: imageURL.path
        )
        let item = TimelineItem(
            itemId: "item-user-inline-image",
            role: .user,
            state: .committed,
            blocks: [
                TimelineBlock(
                    blockId: "item-user-inline-image-text",
                    streaming: false,
                    payload: .text(text: "Here is the screenshot from the failing run.")
                ),
                TimelineBlock(
                    blockId: "item-user-inline-image-attachment",
                    streaming: false,
                    payload: attachment
                ),
            ],
            authoredAtUnixMs: ConversationFixtures.fixedUnixMs,
            attemptId: nil,
            clientId: nil,
            operationId: "operation-user-inline-image",
            turnDurationMs: nil,
            isWorkOnly: false
        )
        return MessageRowView(
            bridge: bridge,
            item: item,
            reasoningVisible: true,
            hostId: SnapshotFixtures.sampleHostId,
            sessionId: SnapshotFixtures.sampleSessionId
        )
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    /// Mixed user bubble: two consecutive images flush against the bubble top,
    /// text below them with the shared inset.
    static func userBubbleMixedSurface(
        imageURLs: [URL],
        bridge: AppStateBridge
    ) -> some View {
        let images = imageURLs.enumerated().map { index, url in
            TimelineBlock(
                blockId: "item-user-mixed-image-\(index)",
                streaming: false,
                payload: payload(reference: "user-mixed-image-\(index)", localPath: url.path)
            )
        }
        let item = TimelineItem(
            itemId: "item-user-mixed-images",
            role: .user,
            state: .committed,
            blocks: [
                TimelineBlock(
                    blockId: "item-user-mixed-text",
                    streaming: false,
                    payload: .text(text: "Here are the two failing screenshots.")
                ),
            ] + images,
            authoredAtUnixMs: ConversationFixtures.fixedUnixMs,
            attemptId: nil,
            clientId: nil,
            operationId: "operation-user-mixed-images",
            turnDurationMs: nil,
            isWorkOnly: false
        )
        return MessageRowView(
            bridge: bridge,
            item: item,
            reasoningVisible: true,
            hostId: SnapshotFixtures.sampleHostId,
            sessionId: SnapshotFixtures.sampleSessionId
        )
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    /// Image-only user message: the rounded image cluster with no gray bubble.
    static func userImagesOnlySurface(
        imageURLs: [URL],
        bridge: AppStateBridge
    ) -> some View {
        let images = imageURLs.enumerated().map { index, url in
            TimelineBlock(
                blockId: "item-user-images-only-\(index)",
                streaming: false,
                payload: payload(reference: "user-images-only-\(index)", localPath: url.path)
            )
        }
        let item = TimelineItem(
            itemId: "item-user-images-only",
            role: .user,
            state: .committed,
            blocks: images,
            authoredAtUnixMs: ConversationFixtures.fixedUnixMs,
            attemptId: nil,
            clientId: nil,
            operationId: "operation-user-images-only",
            turnDurationMs: nil,
            isWorkOnly: false
        )
        return MessageRowView(
            bridge: bridge,
            item: item,
            reasoningVisible: true,
            hostId: SnapshotFixtures.sampleHostId,
            sessionId: SnapshotFixtures.sampleSessionId
        )
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    static func toolAttachmentsSurface(imageURL: URL, fileURL: URL) -> some View {
        ToolLine(
            callId: "call-tool-attachments",
            name: "bash",
            summary: "Screenshot captured",
            state: .succeeded,
            output: "Captured 2 artifacts",
            questions: [],
            attachments: [
                toolAttachment(
                    reference: "tool-image",
                    mediaType: "image/png",
                    name: "screenshot.png",
                    size: 240_000,
                    width: pixelWidth,
                    height: pixelHeight,
                    localPath: imageURL.path
                ),
                toolAttachment(
                    reference: "tool-file",
                    mediaType: "application/pdf",
                    name: "trace.pdf",
                    size: 19,
                    width: 0,
                    height: 0,
                    localPath: fileURL.path
                ),
            ],
            hostId: SnapshotFixtures.sampleHostId,
            sessionId: SnapshotFixtures.sampleSessionId,
            isExpandedOverride: true
        )
        .padding(16)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private static func toolAttachment(
        reference: String,
        mediaType: String,
        name: String,
        size: UInt64,
        width: UInt32,
        height: UInt32,
        localPath: String?
    ) -> ToolAttachment {
        ToolAttachment(
            mediaType: mediaType,
            name: name,
            size: size,
            available: true,
            reference: reference,
            cacheKey: "cache-\(reference)",
            width: width,
            height: height,
            localPath: localPath
        )
    }
}

// MARK: - Full-screen image viewer fixtures

/// Deterministic local images for the native viewer. The suite only writes the
/// files and prewarms the pipeline; every bitmap comes back through
/// `ImagePipeline`.
enum ImageLightboxFixtures {
    static let canvas = CGSize(width: 393, height: 852)

    static func items(_ urls: [URL]) -> [ImageLightboxItem] {
        urls.enumerated().map { index, url in
            ImageLightboxItem(
                url: url,
                name: "golden-\(index + 1).png",
                byteSize: 240_000,
                pixelWidth: Int(InlineImageFixtures.pixelWidth),
                pixelHeight: Int(InlineImageFixtures.pixelHeight)
            )
        }
    }

    static func surface(_ urls: [URL], initialIndex: Int = 0) -> some View {
        ImageLightboxView(
            items: items(urls),
            initialIndex: initialIndex,
            debugImages: bitmaps(urls)
        )
    }

    /// Fixed bitmaps for the debug-only snapshot seam, so the golden captures
    /// the viewer chrome with a real image instead of the async decode spinner.
    static func bitmaps(_ urls: [URL]) -> [String: UIImage] {
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        let renderer = UIGraphicsImageRenderer(
            size: CGSize(
                width: Int(InlineImageFixtures.pixelWidth),
                height: Int(InlineImageFixtures.pixelHeight)
            ),
            format: format
        )
        let image = renderer.image { context in
            UIColor.systemTeal.setFill()
            context.fill(CGRect(x: 0, y: 0, width: 1_200, height: 800))
            UIColor.systemIndigo.setFill()
            context.fill(CGRect(x: 0, y: 496, width: 1_200, height: 304))
        }
        return Dictionary(uniqueKeysWithValues: urls.map { ($0.absoluteString, image) })
    }
}
