// Directory rows and the custom-path sheet for the create sheet. Recent folders
// come from Core's workspace summaries, prioritized by the selected Agent.

import SwiftUI
import WhaleReinMobile

extension SessionCreateView {
    var recentWorkspaces: [WorkspaceSummaryView] {
        guard let bridge else { return [] }
        return bridge.recentWorkspaces(for: hostId, prioritizing: effectiveAgentId)
    }

    var directorySection: some View {
        Section {
            ForEach(recentWorkspaces, id: \.cwd) { workspace in
                directoryRow(
                    title: workspace.name,
                    subtitle: workspace.cwd,
                    selected: directory == .recent(workspace.cwd)
                ) {
                    directory = .recent(workspace.cwd)
                }
            }
            directoryRow(
                title: L10nKey.sessionsCreateAgentDefault.string,
                subtitle: nil,
                selected: directory == .agentDefault
            ) {
                directory = .agentDefault
            }
            customPathRow
        } header: {
            Text(L10nKey.sessionsCreateWorkspace.key)
        } footer: {
            Text(L10nKey.sessionsCreateDirectoryNote.key)
        }
    }

    private var customPathRow: some View {
        Button {
            openCustomPath()
        } label: {
            HStack(spacing: 10) {
                Image(systemName: "folder.badge.plus")
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    Text(L10nKey.sessionsCreateCustomPathTitle.key)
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
        .buttonStyle(.plain)
        .accessibilityIdentifier("create.customPath")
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

    func openCustomPath() {
        if case let .custom(path) = directory {
            draftPath = path
        } else {
            draftPath = bridge?.suggestedCreateCwd(for: hostId) ?? "/"
        }
        showsPathRequired = false
        showsCustomPath = true
    }

    var customPathSheet: some View {
        NavigationStack {
            Form {
                Section {
                    TextField(L10nKey.sessionsCreateCustomPathTitle.key, text: $draftPath)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .font(.callout.monospaced())
                        .submitLabel(.done)
                        .focused($customPathFocused)
                        .onSubmit { applyCustomPath() }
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
                    Button(L10nKey.commonCancel.key) { showsCustomPath = false }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10nKey.sessionsCreateCustomPathApply.key) { applyCustomPath() }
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

    func applyCustomPath() {
        let trimmed = draftPath.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            showsPathRequired = true
            return
        }
        directory = .custom(trimmed)
        showsPathRequired = false
        showsCustomPath = false
    }
}
