// Smoke suite for the golden-snapshot pipeline.
//
// Four representative components prove the whole chain end to end: deterministic
// render -> swift-snapshot-testing record/verify -> canonical
// `__Snapshots__/<bucket>/<kind>/<component>/<state>__<variant>.png` reference ->
// `.local-docs/snapshots/latest/` export -> `results.jsonl` / `run.json`.
//
// These are the only snapshots owned by `infra-ios`; the seven bucket suites add
// their own files under `Suites/`.

import SwiftUI
import WhaleReinMobile
import XCTest

@testable import WhaleRein

@MainActor
final class SmokeSnapshots: XCTestCase {
    /// A short committed Markdown body covering a heading, inline styling and a
    /// list; parsed once so the render is synchronous (no streaming parse race).
    private static let headingMarkdown = """
        ## Golden snapshot heading

        A short committed paragraph with **bold** text, an `inline code` span and a \
        [safe link](https://example.com/docs).

        - first list item
        - second list item with more text
        """

    private static let headingDocument: MarkdownDocument = {
        let configuration = StreamMarkdownConfiguration()
        return StreamMarkdownEngine.parseCommitted(
            headingMarkdown, options: configuration.options(streaming: false)
        )
    }()

    // MARK: - Connection status (bucket 04)

    func test_connectionStatus_healthy() {
        assertSnapshotView(
            indicator(.healthy(agentCount: 2)),
            bucket: .conversation,
            kind: .component,
            component: "smoke-connection-status",
            state: "healthy"
        )
    }

    func test_connectionStatus_hostOfflineCached() {
        assertSnapshotView(
            indicator(.hostOffline(cached: true)),
            bucket: .conversation,
            kind: .component,
            component: "smoke-connection-status",
            state: "host-offline-cached"
        )
    }

    func test_connectionStatus_terminal() {
        assertSnapshotView(
            indicator(.terminal(code: "authorization_revoked")),
            bucket: .conversation,
            kind: .component,
            component: "smoke-connection-status",
            state: "terminal"
        )
    }

    // MARK: - StreamMarkdown heading (bucket 06, light + dark sample)

    func test_streamMarkdownHeading() {
        assertSnapshotView(
            markdownSurface(),
            bucket: .richContent,
            kind: .component,
            component: "smoke-stream-markdown-heading",
            state: "article-basic"
        )
    }

    func test_streamMarkdownHeading_dark() {
        assertSnapshotView(
            markdownSurface(),
            bucket: .richContent,
            kind: .component,
            component: "smoke-stream-markdown-heading",
            state: "article-basic",
            variant: .dark
        )
    }

    // MARK: - Fixtures

    private func indicator(_ presentation: SessionConnectionPresentation) -> some View {
        ConnectionStatusIndicator(presentation: presentation)
            .padding(.horizontal, 16)
            .padding(.vertical, 12)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Color(uiColor: .secondarySystemBackground))
            .clipShape(RoundedRectangle(cornerRadius: 12))
            .padding(20)
    }

    private func markdownSurface() -> some View {
        StreamMarkdownView(document: Self.headingDocument)
            .padding(20)
            .frame(maxWidth: .infinity, alignment: .leading)
    }
}
