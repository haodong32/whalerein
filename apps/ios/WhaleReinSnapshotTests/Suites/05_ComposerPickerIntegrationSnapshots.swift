// Bucket `05-composer-controls` integration snapshots: the real composer with
// the attach anchor, draft tray and unified completion popup fed by Core's
// picker scenarios, plus the New Session host-directory browser pushed from the
// create sheet.

import SwiftUI
import XCTest

@testable import WhaleRein

@MainActor
final class Composer05PickerIntegrationSnapshots: XCTestCase {
    private func composerSurface(_ bridge: AppStateBridge) -> some View {
        VStack(spacing: 0) {
            Spacer(minLength: 0)
            ComposerView(
                bridge: bridge,
                hostId: bridge.openHostId,
                sessionId: bridge.openSessionId,
                focused: .constant(false)
            )
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(.systemBackground))
    }

    func test_composer_draftMixedAttachments() throws {
        let bridge = try AppStateBridge.scenario("picker.draft-mixed-attachments")
        assertSnapshotView(
            composerSurface(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer-picker",
            state: "draft-mixed-attachments",
            canvas: CGSize(width: 393, height: 300)
        )
    }

    func test_composer_completionSlash() throws {
        let bridge = try AppStateBridge.scenario("picker.completion-slash")
        assertSnapshotView(
            composerSurface(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer-picker",
            state: "completion-slash",
            canvas: CGSize(width: 393, height: 480)
        )
    }

    func test_composer_completionAt() throws {
        let bridge = try AppStateBridge.scenario("picker.completion-at")
        assertSnapshotView(
            composerSurface(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer-picker",
            state: "completion-at",
            canvas: CGSize(width: 393, height: 520)
        )
    }

    private func createSheetBackground(_ bridge: AppStateBridge) -> some View {
        SessionCreateView(
            hostId: bridge.openHostId,
            bridge: bridge,
            openConversation: { _, _ in }
        )
    }

    /// The New Session push always opens the browser in single-directory mode;
    /// the scenario projection supplies the page content, so the golden shows
    /// the exact production mode without a live directory read.
    private func sessionCreateBrowser(_ bridge: AppStateBridge) -> some View {
        NavigationStack {
            SessionCreateRemoteBrowserSnapshotHost(
                presentation: bridge.remoteBrowserPresentation
            )
        }
    }

    func test_sessionCreate_remoteBrowserWorkspace() throws {
        let bridge = try AppStateBridge.scenario("picker.remote-browser-workspace")
        assertSnapshotSheet(
            background: createSheetBackground(bridge),
            sheet: sessionCreateBrowser(bridge),
            detent: .large,
            bucket: .composerControls,
            component: "session-create-remote-browser",
            state: "workspace"
        )
    }

    func test_sessionCreate_remoteBrowserTruncated() throws {
        let bridge = try AppStateBridge.scenario("picker.remote-browser-truncated")
        assertSnapshotSheet(
            background: createSheetBackground(bridge),
            sheet: sessionCreateBrowser(bridge),
            detent: .large,
            bucket: .composerControls,
            component: "session-create-remote-browser",
            state: "truncated"
        )
    }

    func test_sessionCreate_remoteBrowserOffline() throws {
        let bridge = try AppStateBridge.scenario("picker.remote-browser-offline")
        assertSnapshotSheet(
            background: createSheetBackground(bridge),
            sheet: sessionCreateBrowser(bridge),
            detent: .large,
            bucket: .composerControls,
            component: "session-create-remote-browser",
            state: "offline"
        )
    }
}

private struct SessionCreateRemoteBrowserSnapshotHost: View {
    let presentation: RemoteBrowserPresentation?

    @State private var searchText = ""
    @State private var filter: RemoteBrowserFilter = .all
    @State private var selectedPaths: Set<String> = []

    var body: some View {
        if let presentation {
            RemoteFileBrowserView(
                hostName: presentation.hostName,
                mode: .singleDirectory,
                breadcrumbs: presentation.breadcrumbs,
                selectedAnchor: .workspace,
                loadState: presentation.loadState,
                entries: presentation.entries,
                searchText: $searchText,
                filter: $filter,
                selectedPaths: $selectedPaths,
                onSelectAnchor: { _ in },
                onNavigatePath: { _ in },
                onCreateFolder: presentation.canCreateFolder ? { _ in nil } : nil,
                onConfirm: {},
                onCancel: nil
            )
        } else {
            ProgressView()
        }
    }
}
