// Apple Files-inspired remote Host file and directory browser.
// Confirmation lives in the native top-right toolbar slot; supports in-place
// pull-to-refresh, interactive keyboard dismissal, hidden-file toggling,
// large-directory pagination, and offline/permission-denied fallbacks.

import SwiftUI

struct RemoteFileBrowserView: View {
    let hostName: String
    let mode: RemoteBrowserMode
    let breadcrumbs: [RemoteBrowserBreadcrumb]
    let selectedAnchor: RemoteBrowserAnchor
    var loadState: RemoteBrowserLoadState = .loaded()
    let entries: [RemoteBrowserEntry]
    var hasMore: Bool = false
    var isLoadingMore: Bool = false
    var isRefreshing: Bool = false
    var loadMoreErrorKey: L10nKey? = nil
    var allowEmptyConfirm: Bool = false
    /// True from the first confirm tap until the sheet is dismissed, so a
    /// second activation cannot dispatch another ApplySelection against the
    /// browser the first one closed.
    var isApplying: Bool = false
    @Binding var searchText: String
    @Binding var filter: RemoteBrowserFilter
    @Binding var selectedPaths: Set<String>
    let onSelectAnchor: (RemoteBrowserAnchor) -> Void
    let onNavigatePath: (String) -> Void
    var onApplyOfflinePath: ((String) -> Void)? = nil
    /// Reportable folder-create action: `nil` on success, localized failure
    /// copy when Core or the Host refused it.
    let onCreateFolder: ((String) async -> String?)?
    var onRefresh: (() async -> Void)? = nil
    var onLoadMore: (() -> Void)? = nil
    let onConfirm: () -> Void
    let onCancel: (() -> Void)?

    @State private var showsManualPath = false
    @State private var manualPathDraft = ""
    @State private var folderCreation = RemoteFolderCreationModel()
    @State private var showHiddenFiles = false
    @FocusState private var focusedField: RemoteBrowserFocusField?

    private var currentLeafName: String {
        breadcrumbs.last?.name ?? "/"
    }

    private var parentPath: String? {
        breadcrumbs.dropLast().last?.fullPath
    }

    private var isOfflineOrFailed: Bool {
        switch loadState {
        case .offline, .failed: return true
        default: return false
        }
    }

    /// Clears folder-create feedback stamped for another directory/anchor.
    private var navigationKey: String {
        "\(selectedAnchor)\u{1F}\(breadcrumbs.last?.fullPath ?? "")"
    }

    private var displayedEntries: [RemoteBrowserEntry] {
        let wantsDotfiles = showHiddenFiles
            || selectedAnchor == .recent
            || searchText.trimmingCharacters(in: .whitespacesAndNewlines).hasPrefix(".")
        if wantsDotfiles { return entries }
        return entries.filter { !$0.isHidden }
    }

    private var confirmTitle: String {
        switch mode {
        case .singleDirectory:
            return L10nKey.remoteBrowserConfirmSelect.string
        case .multiSelectReference:
            let count = selectedPaths.count
            if count > 0 {
                return String(format: L10nKey.remoteBrowserConfirmAddCount.string, count)
            }
            return allowEmptyConfirm
                ? L10n.commonDone.string
                : L10nKey.remoteBrowserConfirmAdd.string
        }
    }

    private var canConfirm: Bool {
        switch mode {
        case .singleDirectory:
            guard case .loaded = loadState else { return false }
            return !breadcrumbs.isEmpty
        case .multiSelectReference:
            return !selectedPaths.isEmpty || allowEmptyConfirm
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
                isRefreshing: isRefreshing,
                searchText: $searchText,
                filter: $filter,
                showHiddenFiles: $showHiddenFiles,
                selectedPaths: $selectedPaths,
                showsManualPath: $showsManualPath,
                manualPathDraft: $manualPathDraft,
                folderCreation: folderCreation,
                focusedField: $focusedField,
                onSelectAnchor: onSelectAnchor,
                onNavigatePath: onNavigatePath,
                onSubmitManualPath: { path in
                    if isOfflineOrFailed, let onApplyOfflinePath {
                        onApplyOfflinePath(path)
                    } else {
                        onNavigatePath(path)
                    }
                },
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
                    Button(L10n.commonCancel.key) {
                        focusedField = nil
                        onCancel()
                    }
                }
            }
            ToolbarItem(placement: .confirmationAction) {
                Button(confirmTitle) {
                    focusedField = nil
                    onConfirm()
                }
                .fontWeight(.semibold)
                .disabled(!canConfirm || isApplying)
                .accessibilityIdentifier("remoteBrowser.confirm")
            }
        }
        .onChange(of: navigationKey) { _, _ in
            folderCreation.navigationDidChange()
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
            .contentShape(Rectangle())
            .onTapGesture { focusedField = nil }

        case let .offline(message):
            unavailableState(
                title: String(format: L10nKey.remoteBrowserOfflineTitle.string, hostName),
                systemImage: "wifi.slash",
                message: message
            )

        case let .failed(message):
            unavailableState(
                title: String(format: L10nKey.remoteBrowserUnavailableTitle.string, hostName),
                systemImage: "exclamationmark.triangle",
                message: message
            )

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
                        focusedField = nil
                        onNavigatePath(parentPath)
                    }
                    .glassButtonStyle(prominent: false, controlSize: .regular)
                }
            }
            .contentShape(Rectangle())
            .onTapGesture { focusedField = nil }

        case let .loaded(truncatedTotal):
            RemoteFileBrowserListView(
                hostName: hostName,
                mode: mode,
                selectedAnchor: selectedAnchor,
                entries: displayedEntries,
                totalEntryCount: entries.count,
                truncatedTotal: truncatedTotal,
                hasMore: hasMore,
                isLoadingMore: isLoadingMore,
                loadMoreErrorKey: loadMoreErrorKey,
                searchText: searchText,
                filter: filter,
                selectedPaths: selectedPaths,
                onToggleSelection: toggleSelection,
                onNavigatePath: onNavigatePath,
                onRefresh: onRefresh,
                onLoadMore: onLoadMore,
                onDismissKeyboard: { focusedField = nil }
            )
        }
    }

    private func unavailableState(
        title: String,
        systemImage: String,
        message: String
    ) -> some View {
        ContentUnavailableView {
            Label(title, systemImage: systemImage)
        } description: {
            Text(verbatim: message)
        } actions: {
            if let onRefresh {
                Button(L10n.commonRetry.key) {
                    focusedField = nil
                    Task { await onRefresh() }
                }
                .glassButtonStyle(prominent: true, controlSize: .regular)
                .accessibilityIdentifier("remoteBrowser.retry")
            }
            if mode == .singleDirectory || onApplyOfflinePath != nil {
                Button(L10nKey.remoteBrowserOfflineEnterPath.key) {
                    manualPathDraft = breadcrumbs.last?.fullPath ?? "/"
                    withAnimation(.snappy(duration: 0.2)) {
                        showsManualPath = true
                    }
                    focusedField = .manualPath
                }
                .glassButtonStyle(prominent: false, controlSize: .regular)
            }
        }
        .contentShape(Rectangle())
        .onTapGesture { focusedField = nil }
    }

    private func toggleSelection(_ path: String) {
        if selectedPaths.contains(path) {
            selectedPaths.remove(path)
        } else {
            selectedPaths.insert(path)
        }
    }
}
