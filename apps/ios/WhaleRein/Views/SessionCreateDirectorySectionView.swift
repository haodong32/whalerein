// Directory rows and the custom-path sheet for the create sheet. Recent folders
// come from Core's workspace summaries, prioritized by the selected Agent.

import SwiftUI
import WhaleReinMobile

struct SessionCreateDirectorySectionView: View {
    let workspaces: [WorkspaceSummaryView]
    let directory: SessionCreateDirectoryChoice
    let bridge: AppStateBridge?
    let hostId: String
    /// A remote Host browser needs a live Host; otherwise the row keeps the
    /// plain custom-path sheet fallback.
    let isHostOnline: Bool
    let onSelectRecent: (String) -> Void
    let onSelectAgentDefault: () -> Void
    let onOpenCustomPath: () -> Void
    var onOpenRemoteBrowser: () -> Void = {}
    let onApplyRemoteDirectory: (String) -> Void

    private static let leadingIconWidth: CGFloat = 22

    var body: some View {
        Section {
            ForEach(workspaces, id: \.cwd) { workspace in
                directoryRow(
                    icon: "folder",
                    title: workspace.name,
                    subtitle: workspace.cwd,
                    selected: directory == .recent(workspace.cwd),
                    accessibilityId: "create.directory.\(workspace.name)"
                ) {
                    onSelectRecent(workspace.cwd)
                }
            }
            if case let .custom(path) = directory {
                let normalized = SessionCreatePresentation.normalizedDisplayPath(path)
                directoryRow(
                    icon: "folder",
                    title: SessionCreatePresentation.folderDisplayName(for: normalized),
                    subtitle: normalized,
                    selected: true,
                    accessibilityId: "create.directory.custom"
                ) {
                    if bridge == nil || !isHostOnline { onOpenCustomPath() }
                }
            }
            directoryRow(
                icon: "house",
                title: L10nKey.sessionsCreateAgentDefault.string,
                subtitle: nil,
                selected: directory == .agentDefault,
                accessibilityId: "create.directory.\(L10nKey.sessionsCreateAgentDefault.string)",
                action: onSelectAgentDefault
            )
            customPathRow
        } header: {
            Text(L10nKey.sessionsCreateWorkspace.key)
        } footer: {
            Text(L10nKey.sessionsCreateDirectoryNote.key)
        }
    }

    /// Remote Host browsing when a live Host and bridge are available; the plain
    /// custom-path sheet otherwise. Always rendered as a single-line action row
    /// with no checkmark or path subtitle mixed into it.
    @ViewBuilder
    private var customPathRow: some View {
        if let bridge, isHostOnline {
            NavigationLink {
                SessionCreateRemoteBrowserView(
                    bridge: bridge,
                    hostId: hostId,
                    initialPath: initialBrowserPath,
                    onApply: onApplyRemoteDirectory
                )
                .onAppear { onOpenRemoteBrowser() }
            } label: {
                browseActionLabel(
                    icon: "folder.badge.magnifyingglass",
                    title: L10nKey.sessionsCreateBrowseFolders.key
                )
            }
            .accessibilityIdentifier("create.customPath")
        } else {
            Button {
                onOpenCustomPath()
            } label: {
                browseActionLabel(
                    icon: "folder.badge.plus",
                    title: L10nKey.sessionsCreateCustomPathTitle.key
                )
            }
            .tint(Color(.label))
            .accessibilityIdentifier("create.customPath")
        }
    }

    private func browseActionLabel(icon: String, title: LocalizedStringKey) -> some View {
        HStack(spacing: 10) {
            Image(systemName: icon)
                .foregroundStyle(Color.accentColor)
                .frame(width: Self.leadingIconWidth, alignment: .center)
                .accessibilityHidden(true)
            Text(title)
                .foregroundStyle(.primary)
                .lineLimit(1)
            Spacer(minLength: 8)
        }
        .contentShape(Rectangle())
    }

    private var initialBrowserPath: String? {
        switch directory {
        case let .custom(path), let .recent(path):
            let trimmed = path.trimmingCharacters(in: .whitespacesAndNewlines)
            return trimmed.isEmpty ? nil : trimmed
        case .agentDefault:
            return nil
        }
    }

    private func directoryRow(
        icon: String,
        title: String,
        subtitle: String?,
        selected: Bool,
        accessibilityId: String,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            HStack(spacing: 10) {
                Image(systemName: icon)
                    .foregroundStyle(.secondary)
                    .frame(width: Self.leadingIconWidth, alignment: .center)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: title)
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                    if let subtitle, !subtitle.isEmpty {
                        Text(verbatim: subtitle)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                }
                Spacer(minLength: 8)
                if selected {
                    Image(systemName: "checkmark")
                        .foregroundStyle(Color.accentColor)
                }
            }
            .contentShape(Rectangle())
        }
        .tint(Color(.label))
        .accessibilityIdentifier(accessibilityId)
    }
}

/// Custom-path entry sheet: validates that the field is not blank before
/// applying the trimmed path to the create sheet.
struct SessionCreateCustomPathSheetView: View {
    @Binding var draftPath: String
    @Binding var showsPathRequired: Bool
    let onApply: () -> Void

    @Environment(\.dismiss) private var dismiss
    @FocusState private var customPathFocused: Bool

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField(L10nKey.sessionsCreateCustomPathTitle.key, text: $draftPath)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .font(.callout.monospaced())
                        .submitLabel(.done)
                        .focused($customPathFocused)
                        .onSubmit { onApply() }
                        .accessibilityIdentifier("create.customPathField")
                } footer: {
                    if showsPathRequired {
                        Text(L10nKey.sessionsCreatePathRequired.key)
                            .foregroundStyle(.red)
                    }
                }
            }
            .navigationTitle(L10nKey.sessionsCreateCustomPathTitle.key)
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(L10nKey.commonCancel.key) { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10nKey.sessionsCreateCustomPathApply.key) { onApply() }
                }
            }
            .presentationDetents([.large])
            .presentationDragIndicator(.visible)
            .task {
                showsPathRequired = false
                try? await Task.sleep(for: .milliseconds(150))
                customPathFocused = true
            }
        }
    }
}
