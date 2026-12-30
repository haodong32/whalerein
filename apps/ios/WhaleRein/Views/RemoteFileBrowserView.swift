// Apple Files-inspired remote Host file and directory browser.
// Confirmation lives in the native top-right toolbar slot; supports loading,
// large-directory truncation notices, and offline/permission-denied fallbacks.

import SwiftUI

struct RemoteFileBrowserView: View {
    let hostName: String
    let mode: RemoteBrowserMode
    let currentPath: String
    let selectedAnchor: RemoteBrowserAnchor
    let loadState: RemoteBrowserLoadState
    let entries: [RemoteBrowserEntry]
    @Binding var searchText: String
    @Binding var filter: RemoteBrowserFilter
    @Binding var selectedPaths: Set<String>
    let onSelectAnchor: (RemoteBrowserAnchor) -> Void
    let onNavigatePath: (String) -> Void
    let onCreateFolder: ((String) -> Void)?
    let onConfirm: () -> Void
    let onCancel: (() -> Void)?

    @State private var showsManualPath = false
    @State private var manualPathDraft = ""
    @State private var showsNewFolder = false
    @State private var newFolderDraft = ""

    init(
        hostName: String,
        mode: RemoteBrowserMode,
        currentPath: String,
        selectedAnchor: RemoteBrowserAnchor,
        loadState: RemoteBrowserLoadState = .loaded(),
        entries: [RemoteBrowserEntry],
        searchText: Binding<String>,
        filter: Binding<RemoteBrowserFilter>,
        selectedPaths: Binding<Set<String>>,
        onSelectAnchor: @escaping (RemoteBrowserAnchor) -> Void,
        onNavigatePath: @escaping (String) -> Void,
        onCreateFolder: ((String) -> Void)?,
        onConfirm: @escaping () -> Void,
        onCancel: (() -> Void)?
    ) {
        self.hostName = hostName
        self.mode = mode
        self.currentPath = currentPath
        self.selectedAnchor = selectedAnchor
        self.loadState = loadState
        self.entries = entries
        self._searchText = searchText
        self._filter = filter
        self._selectedPaths = selectedPaths
        self.onSelectAnchor = onSelectAnchor
        self.onNavigatePath = onNavigatePath
        self.onCreateFolder = onCreateFolder
        self.onConfirm = onConfirm
        self.onCancel = onCancel
    }

    private var pathComponents: [(name: String, fullPath: String)] {
        let parts = currentPath.split(separator: "/").map(String.init)
        var result: [(String, String)] = []
        var acc = ""
        for part in parts {
            acc += "/\(part)"
            result.append((part, acc))
        }
        return result
    }

    private var currentLeafName: String {
        pathComponents.last?.name ?? "/"
    }

    private var parentPath: String? {
        guard pathComponents.count >= 2 else { return nil }
        return pathComponents[pathComponents.count - 2].fullPath
    }

    private var confirmTitle: String {
        switch mode {
        case .singleDirectory:
            return "Select"
        case .multiSelectReference:
            let count = selectedPaths.count
            return count > 0 ? "Add (\(count))" : "Add"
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
                pathComponents: pathComponents,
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
                    Button("Cancel", action: onCancel)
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
        case .loading:
            VStack(spacing: 12) {
                ProgressView()
                Text(verbatim: "Loading \(currentLeafName)…")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)

        case let .offline(message):
            ContentUnavailableView {
                Label("\(hostName) Offline", systemImage: "wifi.slash")
            } description: {
                Text(verbatim: message)
            } actions: {
                Button("Enter Path Manually") {
                    manualPathDraft = currentPath
                    withAnimation(.snappy(duration: 0.2)) {
                        showsManualPath = true
                    }
                }
                .glassButtonStyle(prominent: false, controlSize: .regular)
            }

        case let .permissionDenied(message):
            ContentUnavailableView {
                Label("Permission Denied", systemImage: "lock.shield")
            } description: {
                Text(verbatim: message)
            } actions: {
                if let parentPath {
                    Button("Go to Parent Folder") {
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
                    "No Matching Items",
                    systemImage: "folder",
                    description: Text(mode == .singleDirectory
                        ? "This folder is empty. Tap Select to use it."
                        : "Try another search or switch folders.")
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

                    if let truncatedTotal {
                        HStack(spacing: 6) {
                            Image(systemName: "info.circle")
                                .font(.caption)
                            Text(verbatim: "Showing \(entries.count) of \(truncatedTotal) items — use search to filter.")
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
    }

    @ViewBuilder
    private func entryRow(_ entry: RemoteBrowserEntry) -> some View {
        let isDir = entry.kind == .directory
        let isSelected = selectedPaths.contains(entry.fullPath)

        HStack(spacing: 6) {
            if mode == .multiSelectReference {
                Button {
                    toggleSelection(entry.fullPath)
                } label: {
                    Image(systemName: isSelected ? "checkmark.circle.fill" : "circle")
                        .font(.system(size: 20))
                        .foregroundStyle(isSelected ? Color.accentColor : Color(.tertiaryLabel))
                        .frame(width: 40, height: 40)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(isSelected ? "Deselect \(entry.name)" : "Select \(entry.name)")
            }

            Button {
                if isDir {
                    onNavigatePath(entry.fullPath)
                } else if mode == .multiSelectReference {
                    toggleSelection(entry.fullPath)
                }
            } label: {
                HStack(spacing: 10) {
                    Image(systemName: entry.kind.symbolName)
                        .font(.system(size: 16, weight: .medium))
                        .foregroundStyle(isDir ? Color.accentColor : Color.secondary)
                        .frame(width: 24)
                        .accessibilityHidden(true)

                    VStack(alignment: .leading, spacing: 2) {
                        Text(verbatim: entry.name)
                            .font(.subheadline.weight(isDir ? .medium : .regular))
                            .foregroundStyle(.primary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                        if mode == .multiSelectReference, !searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                            Text(verbatim: entry.relativePath)
                                .font(.caption.monospaced())
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                                .truncationMode(.middle)
                        }
                    }

                    Spacer(minLength: 8)

                    if isDir {
                        Image(systemName: "chevron.right")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.tertiary)
                    }
                }
                .padding(.vertical, 11)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(mode == .singleDirectory && !isDir)
            .opacity(mode == .singleDirectory && !isDir ? 0.38 : 1)
        }
        .padding(.leading, mode == .multiSelectReference ? 6 : 14)
        .padding(.trailing, 14)
    }

    private func toggleSelection(_ path: String) {
        if selectedPaths.contains(path) {
            selectedPaths.remove(path)
        } else {
            selectedPaths.insert(path)
        }
    }
}
