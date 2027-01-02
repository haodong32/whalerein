// Header controls for RemoteFileBrowserView: location segmented control,
// directory-scoped search bar with keyboard dismissal, optional manual path /
// new-folder entry, breadcrumbs, and cross-directory selected pills strip.

import SwiftUI

enum RemoteBrowserFocusField: Hashable {
    case search
    case manualPath
    case newFolder
}

struct RemoteFileBrowserHeaderView: View {
    let hostName: String
    let mode: RemoteBrowserMode
    let currentLeafName: String
    let breadcrumbs: [RemoteBrowserBreadcrumb]
    let selectedAnchor: RemoteBrowserAnchor
    let isRefreshing: Bool
    @Binding var searchText: String
    @Binding var filter: RemoteBrowserFilter
    @Binding var showHiddenFiles: Bool
    @Binding var selectedPaths: Set<String>
    @Binding var showsManualPath: Bool
    @Binding var manualPathDraft: String
    let folderCreation: RemoteFolderCreationModel
    var focusedField: FocusState<RemoteBrowserFocusField?>.Binding
    let onSelectAnchor: (RemoteBrowserAnchor) -> Void
    let onNavigatePath: (String) -> Void
    let onSubmitManualPath: (String) -> Void
    /// Reportable create action: nil on success, localized failure copy when
    /// Core or the Host refused the folder. Awaited by the row so it only
    /// closes and clears the draft after a confirmed success.
    let onCreateFolder: ((String) async -> String?)?

    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private var sortedSelectedPaths: [String] {
        selectedPaths.sorted()
    }

    var body: some View {
        VStack(spacing: 10) {
            if mode == .multiSelectReference {
                Picker("Location", selection: Binding(
                    get: { selectedAnchor },
                    set: { anchor in
                        focusedField.wrappedValue = nil
                        onSelectAnchor(anchor)
                    }
                )) {
                    ForEach(RemoteBrowserAnchor.allCases, id: \.self) { anchor in
                        Text(anchor.title).tag(anchor)
                    }
                }
                .pickerStyle(.segmented)
            }

            HStack(spacing: 8) {
                HStack(spacing: 8) {
                    Image(systemName: "magnifyingglass")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                    TextField(
                        String(
                            format: mode == .singleDirectory
                                ? L10nKey.remoteBrowserSearchFolders.string
                                : L10nKey.remoteBrowserSearchIn.string,
                            selectedAnchor == .recent
                                ? RemoteBrowserAnchor.recent.title
                                : currentLeafName
                        ),
                        text: $searchText
                    )
                    .focused(focusedField, equals: .search)
                    .submitLabel(.search)
                    .onSubmit { focusedField.wrappedValue = nil }
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .font(.subheadline)
                    if isRefreshing && !searchText.isEmpty {
                        ProgressView()
                            .controlSize(.mini)
                    }
                    if !searchText.isEmpty {
                        Button {
                            searchText = ""
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                                .foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                    }
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 12, style: .continuous))

                if focusedField.wrappedValue == .search {
                    Button(L10n.commonCancel.key) {
                        focusedField.wrappedValue = nil
                        if !searchText.isEmpty { searchText = "" }
                    }
                    .font(.subheadline)
                    .transition(.move(edge: .trailing).combined(with: .opacity))
                }
            }
            .animation(
                reduceMotion ? .easeInOut(duration: 0.14) : .snappy(duration: 0.18),
                value: focusedField.wrappedValue == .search
            )

            if showsManualPath {
                HStack(spacing: 8) {
                    TextField(
                        L10nKey.remoteBrowserManualPathPlaceholder.key,
                        text: $manualPathDraft
                    )
                        .focused(focusedField, equals: .manualPath)
                        .submitLabel(.go)
                        .onSubmit { submitManualPath() }
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .font(.footnote.monospaced())
                        .padding(.horizontal, 10)
                        .padding(.vertical, 8)
                        .background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    Button(L10nKey.remoteBrowserGo.key) {
                        submitManualPath()
                    }
                    .glassButtonStyle(prominent: true, controlSize: .small)
                }
            }

            if folderCreation.isShowingRow, let onCreateFolder {
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 8) {
                        TextField(
                            L10nKey.remoteBrowserNewFolderPlaceholder.key,
                            text: Binding(
                                get: { folderCreation.draft },
                                set: { folderCreation.updateDraft($0) }
                            )
                        )
                            .focused(focusedField, equals: .newFolder)
                            .submitLabel(.done)
                            .onSubmit { Task { await submitNewFolder(onCreateFolder) } }
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .font(.subheadline)
                            .padding(.horizontal, 10)
                            .padding(.vertical, 8)
                            .background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                            .disabled(folderCreation.isCreating)
                            .accessibilityIdentifier("remoteBrowser.newFolderField")
                        Button(L10nKey.remoteBrowserCreate.key) {
                            Task { await submitNewFolder(onCreateFolder) }
                        }
                        .glassButtonStyle(prominent: true, controlSize: .small)
                        .disabled(!folderCreation.canSubmit)
                        .accessibilityIdentifier("remoteBrowser.create")
                        if folderCreation.isCreating {
                            ProgressView()
                                .controlSize(.small)
                                .accessibilityIdentifier("remoteBrowser.newFolderProgress")
                        }
                    }
                    if let errorMessage = folderCreation.errorMessage {
                        Label {
                            Text(verbatim: errorMessage)
                        } icon: {
                            Image(systemName: "exclamationmark.triangle.fill")
                        }
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .fixedSize(horizontal: false, vertical: true)
                        .accessibilityIdentifier("remoteBrowser.newFolderError")
                    }
                }
            }

            RemoteFileBrowserBreadcrumbsView(
                mode: mode,
                breadcrumbs: breadcrumbs,
                selectedAnchor: selectedAnchor,
                filter: $filter,
                showHiddenFiles: $showHiddenFiles,
                showsManualPath: $showsManualPath,
                manualPathDraft: $manualPathDraft,
                folderCreation: folderCreation,
                canCreateFolder: onCreateFolder != nil,
                onNavigatePath: onNavigatePath,
                onDismissKeyboard: { focusedField.wrappedValue = nil }
            )

            if mode == .multiSelectReference, !sortedSelectedPaths.isEmpty {
                selectedStrip
            }
        }
        .padding(.horizontal, 16)
        .padding(.top, 8)
        .padding(.bottom, 8)
    }

    private func submitManualPath() {
        let trimmed = manualPathDraft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        focusedField.wrappedValue = nil
        onSubmitManualPath(trimmed)
        showsManualPath = false
    }

    private func submitNewFolder(_ onCreateFolder: @escaping (String) async -> String?) async {
        guard folderCreation.canSubmit else { return }
        focusedField.wrappedValue = nil
        await folderCreation.submit(create: onCreateFolder)
    }

    private var selectedStrip: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 6) {
                ForEach(sortedSelectedPaths, id: \.self) { path in
                    let leaf = RemoteBrowserPath.leafName(of: path)
                    Button {
                        selectedPaths.remove(path)
                    } label: {
                        HStack(spacing: 5) {
                            Text(verbatim: leaf)
                                .font(.caption.weight(.medium))
                                .foregroundStyle(Color.accentColor)
                                .lineLimit(1)
                                .truncationMode(.middle)
                                .frame(maxWidth: 160, alignment: .leading)
                            Image(systemName: "xmark")
                                .font(.system(size: 9, weight: .bold))
                                .foregroundStyle(Color.accentColor.opacity(0.8))
                                .frame(width: 18, height: 18)
                                .accessibilityHidden(true)
                        }
                        .padding(.leading, 9)
                        .padding(.trailing, 5)
                        .padding(.vertical, 4)
                        .background(Color.accentColor.opacity(0.12), in: Capsule())
                        .contentShape(Capsule())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(String(
                        format: L10nKey.remoteBrowserDeselect.string,
                        leaf
                    ))
                }

                if sortedSelectedPaths.count >= 2 {
                    Button(L10nKey.remoteBrowserClear.key) {
                        selectedPaths.removeAll()
                    }
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.secondary)
                    .buttonStyle(.plain)
                    .padding(.horizontal, 6)
                }
            }
        }
        .accessibilityIdentifier("remoteBrowser.selectedStrip")
    }
}
