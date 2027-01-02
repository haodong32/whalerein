// Bucket `05-composer-controls` golden snapshots for the new file/photo/folder
// picker UI: anchored Liquid Glass (+) popover (including clipboard image paste
// and offline host), mixed local/remote draft tray, unified `/` & `@` completion
// popup, and Apple Files-style remote browser (including cross-directory
// selection strip, loading, offline fallback, and large-directory truncation).

import SwiftUI
import XCTest

@testable import WhaleRein

// MARK: - Composer attach anchor

private struct ComposerAttachSnapshotSurface: View {
    let isHostOnline: Bool
    let hasClipboardImage: Bool
    let isCameraAvailable: Bool
    let draftItems: [ComposerDraftItem]

    init(
        isHostOnline: Bool = true,
        hasClipboardImage: Bool = false,
        isCameraAvailable: Bool = true,
        draftItems: [ComposerDraftItem] = []
    ) {
        self.isHostOnline = isHostOnline
        self.hasClipboardImage = hasClipboardImage
        self.isCameraAvailable = isCameraAvailable
        self.draftItems = draftItems
    }

    var body: some View {
        VStack(spacing: 0) {
            Spacer(minLength: 0)
            VStack(spacing: 8) {
                HStack {
                    Text("Claude Sonnet 4 · High")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 10)
                        .padding(.vertical, 5)
                        .background(Color(.secondarySystemBackground), in: Capsule())
                    Spacer()
                }
                ComposerDraftTrayView(items: draftItems, onRemove: { _ in })
                HStack(alignment: .bottom, spacing: 8) {
                    ComposerAttachAnchorView(
                        hostName: "MacBook Pro",
                        isHostOnline: isHostOnline,
                        hasClipboardImage: hasClipboardImage,
                        isCameraAvailable: isCameraAvailable,
                        onSelectRemoteFiles: {},
                        onSelectPhotos: {},
                        onSelectCamera: {},
                        onSelectLocalFiles: {},
                        onPasteClipboardImage: hasClipboardImage ? {} : nil
                    )

                    HStack(alignment: .bottom, spacing: 8) {
                        Text("Message, / command, @ file…")
                            .font(.subheadline)
                            .foregroundStyle(.tertiary)
                            .padding(.leading, 14)
                            .padding(.vertical, 11)
                        Spacer(minLength: 0)
                        Image(systemName: "arrow.up")
                            .font(.system(size: 15, weight: .semibold))
                            .foregroundStyle(.white)
                            .frame(width: 34, height: 34)
                            .background(Color(.tertiarySystemFill), in: Circle())
                            .padding(.trailing, 5)
                            .padding(.bottom, 5)
                    }
                    .frame(minHeight: 44)
                    .liquidGlass(in: RoundedRectangle(cornerRadius: 22, style: .continuous))
                }
            }
            .padding(.horizontal, 14)
            .padding(.bottom, 14)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(.systemBackground))
    }
}

@MainActor
final class Composer05PickerAnchorSnapshots: XCTestCase {
    private let canvas = CGSize(width: 393, height: 140)

    func test_attachAnchor_default() {
        assertSnapshotView(
            ComposerAttachSnapshotSurface(isHostOnline: true),
            bucket: .composerControls,
            kind: .component,
            component: "composer-attach-anchor",
            state: "default",
            canvas: canvas
        )
    }

    func test_attachAnchor_default_dark() {
        assertSnapshotView(
            ComposerAttachSnapshotSurface(isHostOnline: true),
            bucket: .composerControls,
            kind: .component,
            component: "composer-attach-anchor",
            state: "default",
            variant: .dark,
            canvas: canvas
        )
    }
}

// MARK: - Composer draft tray (Local upload vs Remote reference)

@MainActor
final class Composer05PickerDraftTraySnapshots: XCTestCase {
    private let canvas = CGSize(width: 393, height: 140)

    private var mixedItems: [ComposerDraftItem] {
        [
            .localUpload(id: "p1", name: "IMG_4029.png", sizeText: "1.4 MB", kind: .photo, thumbnailPath: nil, stagingPath: nil),
            .remoteRef(
                id: "r1",
                hostName: "MacBook Pro",
                displayPath: "apps/ios/ComposerView.swift",
                fullPath: "/Users/dev/workspace/whalerein/apps/ios/ComposerView.swift",
                kind: .file
            ),
            .remoteRef(
                id: "r2",
                hostName: "MacBook Pro",
                displayPath: "crates/core/app_state",
                fullPath: "/Users/dev/workspace/whalerein/crates/core/app_state",
                kind: .directory
            ),
        ]
    }

    func test_draftTray_mixedLocalAndRemote() {
        assertSnapshotView(
            ComposerSnapshotFixtures.fullWidthSurface(
                ComposerDraftTrayView(items: mixedItems, onRemove: { _ in })
                    .padding(.horizontal, 14)
                    .padding(.vertical, 12)
            ),
            bucket: .composerControls,
            kind: .component,
            component: "composer-draft-tray",
            state: "mixed-local-and-remote",
            canvas: canvas
        )
    }

    func test_draftTray_mixedLocalAndRemote_dark() {
        assertSnapshotView(
            ComposerSnapshotFixtures.fullWidthSurface(
                ComposerDraftTrayView(items: mixedItems, onRemove: { _ in })
                    .padding(.horizontal, 14)
                    .padding(.vertical, 12)
            ),
            bucket: .composerControls,
            kind: .component,
            component: "composer-draft-tray",
            state: "mixed-local-and-remote",
            variant: .dark,
            canvas: canvas
        )
    }
}

// MARK: - Unified `/` and `@` completion popup

@MainActor
final class Composer05PickerCompletionSnapshots: XCTestCase {
    private let canvas = CGSize(width: 393, height: 340)

    private var remoteCompletionItems: [ComposerCompletionItem] {
        [
            ComposerCompletionItem(
                id: "/Users/dev/workspace/whalerein/apps/ios",
                section: "Folder",
                symbolName: "folder.fill",
                title: "ios",
                subtitle: "apps/ios",
                accentSymbol: true
            ),
            ComposerCompletionItem(
                id: "/Users/dev/workspace/whalerein/apps/ios/ComposerView.swift",
                section: "File",
                symbolName: "doc.text",
                title: "ComposerView.swift",
                subtitle: "apps/ios/ComposerView.swift"
            ),
            ComposerCompletionItem(
                id: "/Users/dev/workspace/whalerein/crates/core/app_state/action.rs",
                section: "File",
                symbolName: "doc.text",
                title: "action.rs",
                subtitle: "crates/core/app_state/action.rs"
            ),
        ]
    }

    func test_completion_slashCommandsAndSkills() {
        assertSnapshotView(
            ComposerSnapshotFixtures.surface(
                ComposerCompletionPopupView(
                    trigger: .slash,
                    title: "Commands & Skills",
                    query: "",
                    items: PickerUIShowcaseData.slashCatalog,
                    offlineMessage: nil,
                    footerActionTitle: nil,
                    onSelect: { _ in },
                    onFooterAction: nil,
                    onDismiss: {}
                ),
                padding: 14
            ),
            bucket: .composerControls,
            kind: .component,
            component: "composer-completion-popup",
            state: "slash-commands-and-skills",
            canvas: canvas
        )
    }

    func test_completion_slashCommandsAndSkills_dark() {
        assertSnapshotView(
            ComposerSnapshotFixtures.surface(
                ComposerCompletionPopupView(
                    trigger: .slash,
                    title: "Commands & Skills",
                    query: "",
                    items: PickerUIShowcaseData.slashCatalog,
                    offlineMessage: nil,
                    footerActionTitle: nil,
                    onSelect: { _ in },
                    onFooterAction: nil,
                    onDismiss: {}
                ),
                padding: 14
            ),
            bucket: .composerControls,
            kind: .component,
            component: "composer-completion-popup",
            state: "slash-commands-and-skills",
            variant: .dark,
            canvas: canvas
        )
    }

    func test_completion_slashCommandsAndSkills_largeFont() {
        assertSnapshotView(
            ComposerSnapshotFixtures.surface(
                ComposerCompletionPopupView(
                    trigger: .slash,
                    title: "Commands & Skills",
                    query: "",
                    items: PickerUIShowcaseData.slashCatalog,
                    offlineMessage: nil,
                    footerActionTitle: nil,
                    onSelect: { _ in },
                    onFooterAction: nil,
                    onDismiss: {}
                ),
                padding: 14
            ),
            bucket: .composerControls,
            kind: .component,
            component: "composer-completion-popup",
            state: "slash-commands-and-skills",
            variant: .largeFont,
            canvas: CGSize(width: 393, height: 640)
        )
    }

    func test_completion_atRemoteFiles() {
        assertSnapshotView(
            ComposerSnapshotFixtures.surface(
                ComposerCompletionPopupView(
                    trigger: .at,
                    title: "MacBook Pro · Workspace",
                    query: "comp",
                    items: remoteCompletionItems,
                    offlineMessage: nil,
                    footerActionTitle: "Browse MacBook Pro…",
                    onSelect: { _ in },
                    onFooterAction: {},
                    onDismiss: {}
                ),
                padding: 14
            ),
            bucket: .composerControls,
            kind: .component,
            component: "composer-completion-popup",
            state: "at-remote-files",
            canvas: canvas
        )
    }

    func test_completion_atRemoteFiles_dark() {
        assertSnapshotView(
            ComposerSnapshotFixtures.surface(
                ComposerCompletionPopupView(
                    trigger: .at,
                    title: "MacBook Pro · Workspace",
                    query: "comp",
                    items: remoteCompletionItems,
                    offlineMessage: nil,
                    footerActionTitle: "Browse MacBook Pro…",
                    onSelect: { _ in },
                    onFooterAction: {},
                    onDismiss: {}
                ),
                padding: 14
            ),
            bucket: .composerControls,
            kind: .component,
            component: "composer-completion-popup",
            state: "at-remote-files",
            variant: .dark,
            canvas: canvas
        )
    }

    func test_completion_atRemoteFiles_largeFont() {
        assertSnapshotView(
            ComposerSnapshotFixtures.surface(
                ComposerCompletionPopupView(
                    trigger: .at,
                    title: "MacBook Pro · Workspace",
                    query: "comp",
                    items: remoteCompletionItems,
                    offlineMessage: nil,
                    footerActionTitle: "Browse MacBook Pro…",
                    onSelect: { _ in },
                    onFooterAction: {},
                    onDismiss: {}
                ),
                padding: 14
            ),
            bucket: .composerControls,
            kind: .component,
            component: "composer-completion-popup",
            state: "at-remote-files",
            variant: .largeFont,
            canvas: CGSize(width: 393, height: 550)
        )
    }

    func test_completion_atHostOffline() {
        assertSnapshotView(
            ComposerSnapshotFixtures.surface(
                ComposerCompletionPopupView(
                    trigger: .at,
                    title: "MacBook Pro · Workspace",
                    query: "comp",
                    items: [],
                    offlineMessage: "MacBook Pro is offline.",
                    footerActionTitle: nil,
                    onSelect: { _ in },
                    onFooterAction: nil,
                    onDismiss: {}
                ),
                padding: 14
            ),
            bucket: .composerControls,
            kind: .component,
            component: "composer-completion-popup",
            state: "at-host-offline",
            canvas: CGSize(width: 393, height: 180)
        )
    }

    func test_completion_atLoading() {
        assertSnapshotView(
            ComposerSnapshotFixtures.surface(
                ComposerCompletionPopupView(
                    trigger: .at,
                    title: "MacBook Pro · Workspace",
                    query: "",
                    status: .loading,
                    items: [],
                    offlineMessage: nil,
                    footerActionTitle: "Browse MacBook Pro…",
                    onSelect: { _ in },
                    onFooterAction: {},
                    onDismiss: {}
                ),
                padding: 14
            ),
            bucket: .composerControls,
            kind: .component,
            component: "composer-completion-popup",
            state: "at-loading",
            canvas: CGSize(width: 393, height: 190)
        )
    }
}

// MARK: - Remote file & directory browser sheets

private struct RemoteBrowserSnapshotHost: View {
    let mode: RemoteBrowserMode
    let breadcrumbs: [RemoteBrowserBreadcrumb]
    let loadState: RemoteBrowserLoadState
    let entries: [RemoteBrowserEntry]

    @State private var searchText = ""
    @State private var filter: RemoteBrowserFilter = .all
    @State private var selectedPaths: Set<String>

    init(
        mode: RemoteBrowserMode,
        currentPath: String,
        loadState: RemoteBrowserLoadState = .loaded(),
        entries: [RemoteBrowserEntry],
        selectedPaths: Set<String> = []
    ) {
        self.init(
            mode: mode,
            breadcrumbs: RemoteBrowserPath.breadcrumbs(for: currentPath),
            loadState: loadState,
            entries: entries,
            selectedPaths: selectedPaths
        )
    }

    init(
        mode: RemoteBrowserMode,
        breadcrumbs: [RemoteBrowserBreadcrumb],
        loadState: RemoteBrowserLoadState = .loaded(),
        entries: [RemoteBrowserEntry],
        selectedPaths: Set<String> = []
    ) {
        self.mode = mode
        self.breadcrumbs = breadcrumbs
        self.loadState = loadState
        self.entries = entries
        self._selectedPaths = State(initialValue: selectedPaths)
    }

    var body: some View {
        NavigationStack {
            RemoteFileBrowserView(
                hostName: "MacBook Pro",
                mode: mode,
                breadcrumbs: breadcrumbs,
                selectedAnchor: .workspace,
                loadState: loadState,
                entries: entries,
                searchText: $searchText,
                filter: $filter,
                selectedPaths: $selectedPaths,
                onSelectAnchor: { _ in },
                onNavigatePath: { _ in },
                onCreateFolder: mode == .singleDirectory ? { _ in nil } : nil,
                onConfirm: {},
                onCancel: mode == .multiSelectReference ? {} : nil
            )
        }
    }
}

@MainActor
final class Composer05PickerBrowserSnapshots: XCTestCase {
    private var iosEntries: [RemoteBrowserEntry] {
        PickerUIShowcaseData.defaultRemoteTree()["/Users/dev/workspace/whalerein/apps/ios"] ?? []
    }

    private var rootEntries: [RemoteBrowserEntry] {
        PickerUIShowcaseData.defaultRemoteTree()["/Users/dev/workspace/whalerein"] ?? []
    }

    private var crossDirSelected: Set<String> {
        [
            "/Users/dev/workspace/whalerein/apps/ios/ComposerView.swift",
            "/Users/dev/workspace/whalerein/crates/core/app_state/action.rs",
        ]
    }

    private func conversationBackground(_ bridge: AppStateBridge) -> some View {
        NavigationStack {
            ConversationView(
                bridge: bridge,
                hostId: bridge.openHostId,
                sessionId: bridge.openSessionId,
                sessionTitle: "fix-composer-picker",
                reasoningVisible: true,
                isCached: false
            )
        }
    }

    func test_remoteBrowser_multiSelectWorkspace() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        assertSnapshotSheet(
            background: conversationBackground(bridge),
            sheet: RemoteBrowserSnapshotHost(
                mode: .multiSelectReference,
                currentPath: "/Users/dev/workspace/whalerein/apps/ios",
                entries: iosEntries,
                selectedPaths: crossDirSelected
            ),
            detent: .large,
            bucket: .composerControls,
            component: "remote-file-browser",
            state: "multi-select-workspace"
        )
    }

    func test_remoteBrowser_multiSelectWorkspace_dark() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        assertSnapshotSheet(
            background: conversationBackground(bridge),
            sheet: RemoteBrowserSnapshotHost(
                mode: .multiSelectReference,
                currentPath: "/Users/dev/workspace/whalerein/apps/ios",
                entries: iosEntries,
                selectedPaths: crossDirSelected
            ),
            detent: .large,
            bucket: .composerControls,
            component: "remote-file-browser",
            state: "multi-select-workspace",
            variant: .dark
        )
    }

    func test_remoteBrowser_singleDirectoryCreate() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        assertSnapshotSheet(
            background: conversationBackground(bridge),
            sheet: RemoteBrowserSnapshotHost(
                mode: .singleDirectory,
                currentPath: "/Users/dev/workspace/whalerein",
                entries: rootEntries
            ),
            detent: .large,
            bucket: .composerControls,
            component: "remote-file-browser",
            state: "single-directory-create"
        )
    }

    func test_remoteBrowser_singleDirectoryCreate_dark() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        assertSnapshotSheet(
            background: conversationBackground(bridge),
            sheet: RemoteBrowserSnapshotHost(
                mode: .singleDirectory,
                currentPath: "/Users/dev/workspace/whalerein",
                entries: rootEntries
            ),
            detent: .large,
            bucket: .composerControls,
            component: "remote-file-browser",
            state: "single-directory-create",
            variant: .dark
        )
    }

    func test_remoteBrowser_loading() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        assertSnapshotSheet(
            background: conversationBackground(bridge),
            sheet: RemoteBrowserSnapshotHost(
                mode: .multiSelectReference,
                currentPath: "/Users/dev/workspace/whalerein/apps/ios",
                loadState: .loading,
                entries: []
            ),
            detent: .large,
            bucket: .composerControls,
            component: "remote-file-browser",
            state: "loading"
        )
    }

    func test_remoteBrowser_offlineFallback() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        assertSnapshotSheet(
            background: conversationBackground(bridge),
            sheet: RemoteBrowserSnapshotHost(
                mode: .singleDirectory,
                currentPath: "/Users/dev/workspace/whalerein",
                loadState: .offline(message: "Reconnect MacBook Pro or enter a path manually."),
                entries: []
            ),
            detent: .large,
            bucket: .composerControls,
            component: "remote-file-browser",
            state: "offline-fallback"
        )
    }

    func test_remoteBrowser_truncatedLargeDir() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        assertSnapshotSheet(
            background: conversationBackground(bridge),
            sheet: RemoteBrowserSnapshotHost(
                mode: .multiSelectReference,
                currentPath: "/Users/dev/workspace/whalerein/apps/ios",
                loadState: .loaded(truncatedTotal: 1420),
                entries: iosEntries
            ),
            detent: .large,
            bucket: .composerControls,
            component: "remote-file-browser",
            state: "truncated-large-dir"
        )
    }
}

// MARK: - Windows Host paths (Core-projected breadcrumbs)

@MainActor
final class Composer05PickerWindowsPathSnapshots: XCTestCase {
    private func conversationBackground(_ bridge: AppStateBridge) -> some View {
        NavigationStack {
            ConversationView(
                bridge: bridge,
                hostId: bridge.openHostId,
                sessionId: bridge.openSessionId,
                sessionTitle: "fix-composer-picker",
                reasoningVisible: true,
                isCached: false
            )
        }
    }

    /// A Windows Host returns `C:\Users\...\workspace`; the trail is projected by
    /// Core, so the shell must render drive letters and `\` separators without
    /// ever splitting the path itself.
    func test_remoteBrowser_windowsDriveBreadcrumbs() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        assertSnapshotSheet(
            background: conversationBackground(bridge),
            sheet: RemoteBrowserSnapshotHost(
                mode: .singleDirectory,
                breadcrumbs: RemoteBrowserPath.breadcrumbs(
                    for: "C:\\Users\\dev\\workspace"
                ),
                entries: [
                    RemoteBrowserEntry(
                        name: "whalerein",
                        fullPath: "C:\\Users\\dev\\workspace\\whalerein",
                        relativePath: "whalerein",
                        kind: .directory
                    ),
                    RemoteBrowserEntry(
                        name: "notes.md",
                        fullPath: "C:\\Users\\dev\\workspace\\notes.md",
                        relativePath: "notes.md",
                        kind: .file
                    ),
                ]
            ),
            detent: .large,
            bucket: .composerControls,
            component: "remote-file-browser",
            state: "windows-drive-breadcrumbs"
        )
    }
}

// MARK: - Pre-send attachment preview

@MainActor
final class Composer05PickerPreviewSnapshots: XCTestCase {
    private func conversationBackground(_ bridge: AppStateBridge) -> some View {
        NavigationStack {
            ConversationView(
                bridge: bridge,
                hostId: bridge.openHostId,
                sessionId: bridge.openSessionId,
                sessionTitle: "fix-composer-picker",
                reasoningVisible: true,
                isCached: false
            )
        }
    }

    func test_draftPreview_localFileMetadata() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        assertSnapshotSheet(
            background: conversationBackground(bridge),
            sheet: ComposerDraftPreviewSheet(
                item: .localUpload(
                    id: "p1",
                    name: "build-output.log",
                    sizeText: "248 KB",
                    kind: .file,
                    thumbnailPath: nil,
                    stagingPath: nil
                )
            ),
            detent: .medium,
            bucket: .composerControls,
            component: "composer-draft-preview",
            state: "local-file-metadata"
        )
    }

    func test_draftPreview_remoteReferenceMetadata() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        assertSnapshotSheet(
            background: conversationBackground(bridge),
            sheet: ComposerDraftPreviewSheet(
                item: .remoteRef(
                    id: "r1",
                    hostName: "MacBook Pro",
                    displayPath: "apps/ios/ComposerView.swift",
                    fullPath: "/Users/dev/workspace/whalerein/apps/ios/ComposerView.swift",
                    kind: .file
                )
            ),
            detent: .medium,
            bucket: .composerControls,
            component: "composer-draft-preview",
            state: "remote-reference-metadata"
        )
    }
}
