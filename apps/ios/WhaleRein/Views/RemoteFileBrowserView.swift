// Apple Files-inspired remote Host file and directory browser.
// Confirmation lives in the native top-right toolbar slot; supports loading,
// large-directory truncation notices, and offline/permission-denied fallbacks.

import SwiftUI

struct RemoteFileBrowserView: View {
    let hostName: String
    let mode: RemoteBrowserMode
    /// Core-projected breadcrumb trail for the current directory. The shell never
    /// splits `currentPath` itself, so Windows drive letters and backslashes are
    /// presented exactly as the Host canonicalized them.
    let breadcrumbs: [RemoteBrowserBreadcrumb]
    let selectedAnchor: RemoteBrowserAnchor
    let loadState: RemoteBrowserLoadState
    let entries: [RemoteBrowserEntry]
    let hasMore: Bool
    let isLoadingMore: Bool
    @Binding var searchText: String
    @Binding var filter: RemoteBrowserFilter
    @Binding var selectedPaths: Set<String>
    let onSelectAnchor: (RemoteBrowserAnchor) -> Void
    let onNavigatePath: (String) -> Void
    let onCreateFolder: ((String) -> Void)?
    let onRefresh: (() async -> Void)?
    let onLoadMore: (() -> Void)?
    let onConfirm: () -> Void
    let onCancel: (() -> Void)?

    @State private var showsManualPath = false
    @State private var manualPathDraft = ""
    @State private var showsNewFolder = false
    @State private var newFolderDraft = ""

    init(
        hostName: String,
        mode: RemoteBrowserMode,
        breadcrumbs: [RemoteBrowserBreadcrumb],
        selectedAnchor: RemoteBrowserAnchor,
        loadState: RemoteBrowserLoadState = .loaded(),
        entries: [RemoteBrowserEntry],
        hasMore: Bool = false,
        isLoadingMore: Bool = false,
        searchText: Binding<String>,
        filter: Binding<RemoteBrowserFilter>,
        selectedPaths: Binding<Set<String>>,
        onSelectAnchor: @escaping (RemoteBrowserAnchor) -> Void,
        onNavigatePath: @escaping (String) -> Void,
        onCreateFolder: ((String) -> Void)?,
        onRefresh: (() async -> Void)? = nil,
        onLoadMore: (() -> Void)? = nil,
        onConfirm: @escaping () -> Void,
        onCancel: (() -> Void)?
    ) {
        self.hostName = hostName
        self.mode = mode
        self.breadcrumbs = breadcrumbs
        self.selectedAnchor = selectedAnchor
        self.loadState = loadState
        self.entries = entries
        self.hasMore = hasMore
        self.isLoadingMore = isLoadingMore
        self._searchText = searchText
        self._filter = filter
        self._selectedPaths = selectedPaths
        self.onSelectAnchor = onSelectAnchor
        self.onNavigatePath = onNavigatePath
        self.onCreateFolder = onCreateFolder
        self.onRefresh = onRefresh
        self.onLoadMore = onLoadMore
        self.onConfirm = onConfirm
        self.onCancel = onCancel
    }

    private var currentLeafName: String {
        breadcrumbs.last?.name ?? "/"
    }

    private var parentPath: String? {
        breadcrumbs.dropLast().last?.fullPath
    }

    private var confirmTitle: String {
        switch mode {
        case .singleDirectory:
            return L10nKey.remoteBrowserConfirmSelect.string
        case .multiSelectReference:
            let count = selectedPaths.count
            guard count > 0 else { return L10nKey.remoteBrowserConfirmAdd.string }
            return String(format: L10nKey.remoteBrowserConfirmAddCount.string, count)
        }
    }

    private var canConfirm: Bool {
        switch mode {
        case .singleDirectory: true
        case .multiSelectReference: !selectedPaths.isEmpty
        }
    }

    var body: some View {
        VStack(spacing: 0) {
            RemoteFileBrowserHeaderView(
                hostName: hostName,
                mode: mode,
                currentLeafName: currentLeafName,
                breadcrumbs: breadcrumbs,
                selectedAnchor: selectedAnchor,
                searchText: $searchText,
                filter: $filter,
                selectedPaths: $selectedPaths,
                showsManualPath: $showsManualPath,
                manualPathDraft: $manualPathDraft,
                showsNewFolder: $showsNewFolder,
                newFolderDraft: $newFolderDraft,
                onSelectAnchor: onSelectAnchor,
                onNavigatePath: onNavigatePath,
                onCreateFolder: onCreateFolder
            )
            contentArea
        }
        .background(Color(.systemGroupedBackground))
        .navigationTitle(mode == .singleDirectory ? currentLeafName : hostName)
        .inlineNavigationTitle()
        .toolbar {
            if let onCancel {
                ToolbarItem(placement: .cancellationAction) {
                    Button(L10n.commonCancel.key, action: onCancel)
                }
            }
            ToolbarItem(placement: .confirmationAction) {
                Button(confirmTitle, action: onConfirm)
                    .fontWeight(.semibold)
                    .disabled(!canConfirm)
                    .accessibilityIdentifier("remoteBrowser.confirm")
            }
        }
    }

    @ViewBuilder
    private var contentArea: some View {
        switch loadState {
        case .idle, .loading:
            VStack(spacing: 12) {
                ProgressView()
                Text(verbatim: String(
                    format: L10nKey.remoteBrowserLoading.string,
                    currentLeafName
                ))
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)

        case let .offline(message):
            ContentUnavailableView {
                Label(
                    String(format: L10nKey.remoteBrowserOfflineTitle.string, hostName),
                    systemImage: "wifi.slash"
                )
            } description: {
                Text(verbatim: message)
            } actions: {
                Button(L10nKey.remoteBrowserOfflineEnterPath.key) {
                    manualPathDraft = breadcrumbs.last?.fullPath ?? "/"
                    withAnimation(.snappy(duration: 0.2)) {
                        showsManualPath = true
                    }
                }
                .glassButtonStyle(prominent: false, controlSize: .regular)
            }

        case let .failed(message):
            ContentUnavailableView {
                Label(
                    String(
                        format: L10nKey.remoteBrowserUnavailableTitle.string,
                        hostName
                    ),
                    systemImage: "exclamationmark.triangle"
                )
            } description: {
                Text(verbatim: message)
            } actions: {
                Button(L10nKey.remoteBrowserOfflineEnterPath.key) {
                    manualPathDraft = breadcrumbs.last?.fullPath ?? "/"
                    withAnimation(.snappy(duration: 0.2)) {
                        showsManualPath = true
                    }
                }
                .glassButtonStyle(prominent: false, controlSize: .regular)
            }

        case let .permissionDenied(message):
            ContentUnavailableView {
                Label(
                    L10nKey.remoteBrowserPermissionDeniedTitle.string,
                    systemImage: "lock.shield"
                )
            } description: {
                Text(verbatim: message)
            } actions: {
                if let parentPath {
                    Button(L10nKey.remoteBrowserGoToParent.key) {
                        onNavigatePath(parentPath)
                    }
                    .glassButtonStyle(prominent: false, controlSize: .regular)
                }
            }

        case let .loaded(truncatedTotal):
            entryList(truncatedTotal: truncatedTotal)
        }
    }

    private func entryList(truncatedTotal: Int?) -> some View {
        ScrollView {
            if entries.isEmpty {
                ContentUnavailableView(
                    L10nKey.remoteBrowserEmptyTitle.string,
                    systemImage: "folder",
                    description: Text(mode == .singleDirectory
                        ? L10nKey.remoteBrowserEmptySingle.string
                        : L10nKey.remoteBrowserEmptyMulti.string)
                )
                .padding(.top, 40)
            } else {
                VStack(spacing: 10) {
                    LazyVStack(spacing: 0) {
                        ForEach(Array(entries.enumerated()), id: \.element.id) { index, entry in
                            entryRow(entry)
                            if index < entries.count - 1 {
                                Divider()
                                    .padding(.leading, mode == .multiSelectReference ? 86 : 48)
                            }
                        }
                    }
                    .background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 16, style: .continuous))

                    if hasMore, let onLoadMore {
                        Button(action: onLoadMore) {
                            if isLoadingMore {
                                ProgressView().controlSize(.small)
                            } else {
                                Text(L10nKey.remoteBrowserLoadMore.key)
                                    .font(.footnote.weight(.medium))
                            }
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                        .disabled(isLoadingMore)
                        .accessibilityIdentifier("remoteBrowser.loadMore")
                    }

                    if let truncatedTotal {
                        HStack(spacing: 6) {
                            Image(systemName: "info.circle")
                                .font(.caption)
                            Text(verbatim: String(
                                format: L10nKey.remoteBrowserTruncated.string,
                                entries.count,
                                truncatedTotal
                            ))
                                .font(.caption)
                        }
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 6)
                    }
                }
                .padding(.horizontal, 16)
                .padding(.bottom, 24)
            }
        }
        .refreshable {
            await onRefresh?()
        }
    }

    @ViewBuilder
    private func entryRow(_ entry: RemoteBrowserEntry) -> some View {
        RemoteFileBrowserEntryRow(
            entry: entry,
            mode: mode,
            isSelected: selectedPaths.contains(entry.fullPath),
            showsRelativePath: mode == .multiSelectReference
                && !searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
            onToggleSelection: { toggleSelection(entry.fullPath) },
            onNavigate: { onNavigatePath(entry.fullPath) }
        )
    }

    private func toggleSelection(_ path: String) {
        if selectedPaths.contains(path) {
            selectedPaths.remove(path)
        } else {
            selectedPaths.insert(path)
        }
    }
}
