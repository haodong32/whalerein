// Directory rows and the custom-path sheet for the create sheet. Recent folders
// come from Core's workspace summaries, prioritized by the selected Agent.

import SwiftUI
import WhaleReinMobile

struct SessionCreateDirectorySectionView: View {
    let workspaces: [WorkspaceSummaryView]
    let directory: SessionCreateDirectoryChoice
    let bridge: AppStateBridge?
    let hostId: String
    let hostName: String
    /// A remote Host browser needs a live Host; otherwise the row keeps the
    /// plain custom-path sheet fallback.
    let isHostOnline: Bool
    let onSelectRecent: (String) -> Void
    let onSelectAgentDefault: () -> Void
    let onOpenCustomPath: () -> Void
    let onApplyRemoteDirectory: (String) -> Void

    var body: some View {
        Section {
            ForEach(workspaces, id: \.cwd) { workspace in
                directoryRow(
                    title: workspace.name,
                    subtitle: workspace.cwd,
                    selected: directory == .recent(workspace.cwd)
                ) {
                    onSelectRecent(workspace.cwd)
                }
            }
            directoryRow(
                title: L10nKey.sessionsCreateAgentDefault.string,
                subtitle: nil,
                selected: directory == .agentDefault,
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
    /// custom-path sheet otherwise. Both paths write the same directory choice.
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
            } label: {
                customPathLabel(browsing: true)
            }
            .accessibilityIdentifier("create.customPath")
        } else {
            Button {
                onOpenCustomPath()
            } label: {
                customPathLabel(browsing: false)
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("create.customPath")
        }
    }

    private func customPathLabel(browsing: Bool) -> some View {
        HStack(spacing: 10) {
            Image(systemName: browsing ? "laptopcomputer" : "folder.badge.plus")
                .foregroundStyle(.secondary)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text(browsing
                    ? browseTitle
                    : L10nKey.sessionsCreateCustomPathTitle.string)
                    .foregroundStyle(.primary)
                if case let .custom(path) = directory {
                    Text(verbatim: path)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
            }
            Spacer(minLength: 8)
            if case .custom = directory {
                Image(systemName: "checkmark")
                    .foregroundStyle(.tint)
            }
        }
        .contentShape(Rectangle())
    }

    private var browseTitle: String {
        String(format: L10nKey.sessionsCreateBrowseFolders.string, hostName)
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
        title: String,
        subtitle: String?,
        selected: Bool,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            HStack(spacing: 10) {
                Image(systemName: "folder")
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: title)
                        .foregroundStyle(.primary)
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
                        .foregroundStyle(.tint)
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("create.directory.\(title)")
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
