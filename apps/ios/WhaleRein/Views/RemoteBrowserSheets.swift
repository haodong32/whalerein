// Bound remote browser surfaces.
//
// One content view binds Core's browser projection to the pure Phase 1
// `RemoteFileBrowserView`; the composer sheet and the New Session push each own
// only their navigation and apply semantics.

import SwiftUI

/// Renders the open browser page from Core's projection.
struct RemoteBrowserContentView: View {
    let bridge: AppStateBridge
    var allowEmptyConfirm: Bool = false
    var onApplyOfflinePath: ((String) -> Void)? = nil
    let onConfirm: () -> Void
    let onCancel: (() -> Void)?

    var body: some View {
        if let browser = bridge.remoteBrowserPresentation {
            RemoteFileBrowserView(
                hostName: browser.hostName,
                mode: browser.mode,
                breadcrumbs: browser.breadcrumbs,
                selectedAnchor: browser.anchor,
                loadState: browser.loadState,
                entries: browser.entries,
                hasMore: browser.hasMore,
                isLoadingMore: browser.isLoadingMore,
                isRefreshing: browser.isRefreshing,
                loadMoreErrorKey: browser.loadMoreErrorKey,
                allowEmptyConfirm: allowEmptyConfirm,
                searchText: Binding(
                    get: { bridge.remoteBrowserPresentation?.searchQuery ?? "" },
                    set: { bridge.searchRemoteBrowser($0) }
                ),
                filter: Binding(
                    get: { bridge.remoteBrowserPresentation?.filter ?? .all },
                    set: { bridge.setRemoteBrowserFilter($0) }
                ),
                selectedPaths: Binding(
                    get: { Set(bridge.remoteBrowserPresentation?.selectedPaths ?? []) },
                    set: { bridge.setRemoteBrowserSelection($0) }
                ),
                onSelectAnchor: { bridge.selectRemoteBrowserAnchor($0) },
                onNavigatePath: { bridge.navigateRemoteBrowser(to: $0) },
                onApplyOfflinePath: onApplyOfflinePath,
                onCreateFolder: browser.canCreateFolder
                    ? { bridge.createRemoteFolder(named: $0) }
                    : nil,
                onRefresh: { await bridge.refreshRemoteBrowser() },
                onLoadMore: { bridge.loadMoreRemoteBrowser() },
                onConfirm: onConfirm,
                onCancel: onCancel
            )
        } else {
            ProgressView()
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .background(Color(.systemGroupedBackground))
        }
    }
}

/// Composer `+` → Host Files sheet: reference picking for the current prompt.
struct RemoteBrowserSheetView: View {
    let bridge: AppStateBridge
    let mode: RemoteBrowserMode
    /// True only for `+` → Host Files, where the browser was seeded with the
    /// draft's remote cards and an empty confirm clears them.
    var seedFromDraftCards: Bool = false

    @Environment(\.dismiss) private var dismiss
    @State private var didConfirm = false
    @State private var hadInitialSelection = false

    var body: some View {
        NavigationStack {
            RemoteBrowserContentView(
                bridge: bridge,
                allowEmptyConfirm: hadInitialSelection,
                onConfirm: {
                    didConfirm = true
                    Task {
                        await bridge.applyRemoteBrowserSelection()
                        dismiss()
                    }
                },
                onCancel: {
                    didConfirm = true
                    bridge.closeRemoteBrowser()
                    dismiss()
                }
            )
        }
        .onAppear {
            let seedPaths = RemoteBrowserSeed.paths(
                draftRemotePaths: bridge.conversation?.draftRemoteRefs.map(\.fullPath) ?? [],
                mode: mode,
                seedFromDraftCards: seedFromDraftCards
            )
            hadInitialSelection = RemoteBrowserSeed.allowsEmptyConfirm(seedPaths: seedPaths)
        }
        .onDisappear {
            if !didConfirm {
                bridge.closeRemoteBrowser()
            }
        }
    }
}

/// New Session → Browse Host Folders push: single-directory picking.
struct SessionCreateRemoteBrowserView: View {
    let bridge: AppStateBridge
    let hostId: String
    let initialPath: String?
    let onApply: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var didOpen = false
    @State private var didConfirm = false

    var body: some View {
        RemoteBrowserContentView(
            bridge: bridge,
            onApplyOfflinePath: { path in
                didConfirm = true
                bridge.closeRemoteBrowser()
                onApply(path)
                dismiss()
            },
            onConfirm: {
                didConfirm = true
                let applied = bridge.remoteBrowserPresentation?.currentPath
                Task {
                    await bridge.applyRemoteBrowserSelection()
                    if let applied, !applied.isEmpty {
                        onApply(applied)
                    }
                    dismiss()
                }
            },
            onCancel: nil
        )
        .onAppear {
            guard !didOpen else { return }
            didOpen = true
            bridge.openRemoteBrowser(
                hostId: hostId,
                mode: .singleDirectory,
                initialPath: initialPath
            )
        }
        .onDisappear {
            if !didConfirm {
                bridge.closeRemoteBrowser()
            }
        }
    }
}
