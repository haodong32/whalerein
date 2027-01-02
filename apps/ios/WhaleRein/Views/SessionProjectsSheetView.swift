// Searchable & pinnable Projects Directory sheet opened from the fixed
// trailing folder anchor on the Workspace Rail or the overflow menu.

import SwiftUI
import WhaleReinMobile

struct SessionProjectsSheetView: View {
    let workspaces: [WorkspaceSummaryView]
    let selectedCwd: String?
    let pinnedCwds: Set<String>
    let canCreate: Bool
    let onSelectCwd: (String?) -> Void
    let onTogglePin: (String) -> Void
    let onCreateInWorkspace: (WorkspaceSummaryView) -> Void

    @Environment(\.dismiss) private var dismiss
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize
    @State private var filterText = ""

    var body: some View {
        NavigationStack {
            List {
                if !isFiltering, !priorityWorkspaces.isEmpty {
                    Section {
                        ForEach(priorityWorkspaces, id: \.cwd) { workspace in
                            projectRow(workspace)
                        }
                    } header: {
                        Text(L10n.sessionsProjectsActiveAndPinned.key)
                            .font(.footnote.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .textCase(nil)
                    }
                }

                if !remainingWorkspaces.isEmpty {
                    Section {
                        ForEach(remainingWorkspaces, id: \.cwd) { workspace in
                            projectRow(workspace)
                        }
                    } header: {
                        if !isFiltering, !priorityWorkspaces.isEmpty {
                            Text(verbatim: String.localizedStringWithFormat(
                                NSLocalizedString(L10nKey.sessionsProjectsAllCount.rawValue, comment: ""),
                                Int64(remainingWorkspaces.count)
                            ))
                            .font(.footnote.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .textCase(nil)
                        }
                    }
                }

                if filteredWorkspaces.isEmpty {
                    Section {
                        ContentUnavailableView.search(text: filterText)
                            .listRowBackground(Color.clear)
                    }
                }
            }
            .listStyle(.insetGrouped)
            .listSectionSpacing(.compact)
            .searchable(text: $filterText, placement: .navigationBarDrawer(displayMode: .always))
            .navigationTitle(Text(L10n.sessionsModeProjects.key))
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button {
                        dismiss()
                    } label: {
                        Image(systemName: "xmark")
                            .font(.body.weight(.semibold))
                    }
                    .accessibilityLabel(Text(L10n.commonClose.key))
                    .accessibilityIdentifier("projectsSheet.close")
                }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }

    private var isFiltering: Bool {
        !filterText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private var sortedWorkspaces: [WorkspaceSummaryView] {
        WorkspaceAppearance.ranked(workspaces, pinnedCwds: pinnedCwds)
    }

    private var filteredWorkspaces: [WorkspaceSummaryView] {
        guard isFiltering else { return sortedWorkspaces }
        return WorkspaceAppearance.matching(sortedWorkspaces, query: filterText)
    }

    private var priorityWorkspaces: [WorkspaceSummaryView] {
        filteredWorkspaces.filter { $0.activeCount > 0 || pinnedCwds.contains($0.cwd) }
    }

    private var remainingWorkspaces: [WorkspaceSummaryView] {
        guard !isFiltering else { return filteredWorkspaces }
        return filteredWorkspaces.filter { $0.activeCount == 0 && !pinnedCwds.contains($0.cwd) }
    }

    private func projectRow(_ workspace: WorkspaceSummaryView) -> some View {
        let isSelected = selectedCwd == workspace.cwd
        let isPinned = pinnedCwds.contains(workspace.cwd)
        let isActive = workspace.activeCount > 0
        let isAccessibility = dynamicTypeSize.isAccessibilitySize
        let countLabel = String.localizedStringWithFormat(
            NSLocalizedString(L10nKey.sessionsProjectCount.rawValue, comment: ""),
            Int64(workspace.sessionCount)
        )

        return HStack(alignment: isAccessibility ? .top : .center, spacing: 4) {
            Button {
                onSelectCwd(isSelected ? nil : workspace.cwd)
                dismiss()
            } label: {
                HStack(alignment: isAccessibility ? .top : .center, spacing: 10) {
                    Image(systemName: isActive ? "folder.fill" : "folder")
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(isActive ? Color.accentColor : Color.secondary)
                        .frame(width: 30, height: 30)
                        .background(
                            isActive
                                ? Color.accentColor.opacity(0.12)
                                : Color(.secondarySystemFill),
                            in: RoundedRectangle(cornerRadius: 8, style: .continuous)
                        )
                        .accessibilityHidden(true)

                    if isAccessibility {
                        accessibilityTitleBlock(
                            workspace,
                            isSelected: isSelected,
                            isActive: isActive,
                            countLabel: countLabel
                        )
                    } else {
                        regularTitleBlock(
                            workspace,
                            isSelected: isSelected,
                            isActive: isActive,
                            countLabel: countLabel
                        )
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.borderless)
            .tint(Color(.label))
            .accessibilityAddTraits(isSelected ? .isSelected : [])

            HStack(spacing: 0) {
                Button {
                    onTogglePin(workspace.cwd)
                } label: {
                    Image(systemName: isPinned ? "star.fill" : "star")
                        .font(.footnote)
                        .foregroundStyle(isPinned ? .orange : Color(.tertiaryLabel))
                        .frame(minWidth: 44, minHeight: 44)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.borderless)
                .accessibilityLabel(Text(isPinned ? L10n.sessionsProjectsUnpin.key : L10n.sessionsProjectsPin.key))
                .accessibilityAddTraits(isPinned ? .isSelected : [])
                .accessibilityIdentifier("projectsSheet.pin.\(workspace.cwd)")

                if canCreate {
                    Button {
                        onCreateInWorkspace(workspace)
                    } label: {
                        Image(systemName: "plus")
                            .font(.caption.weight(.bold))
                            .foregroundStyle(Color.accentColor)
                            .frame(width: 28, height: 28)
                            .background(Color(.secondarySystemFill), in: Circle())
                            .frame(minWidth: 44, minHeight: 44)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.borderless)
                    .accessibilityLabel(Text(L10n.sessionsCreateTitle.key))
                    .accessibilityValue(Text(verbatim: workspace.name))
                    .accessibilityIdentifier("projectsSheet.create.\(workspace.cwd)")
                }
            }
        }
        .listRowBackground(isSelected ? Color.accentColor.opacity(0.08) : Color(.secondarySystemGroupedBackground))
        .accessibilityIdentifier("projectsSheet.row.\(workspace.cwd)")
    }

    /// Default-size title line: the name, selection check and active capsule
    /// share one line with the count, which keeps the rows compact.
    private func regularTitleBlock(
        _ workspace: WorkspaceSummaryView,
        isSelected: Bool,
        isActive: Bool,
        countLabel: String
    ) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack(spacing: 5) {
                Text(verbatim: workspace.name)
                    .font(.body.weight(.medium))
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                    .minimumScaleFactor(0.8)
                if isSelected {
                    Image(systemName: "checkmark")
                        .font(.caption.weight(.bold))
                        .foregroundStyle(Color.accentColor)
                        .accessibilityHidden(true)
                }
                if isActive {
                    activeCountCapsule(workspace)
                }
                Spacer(minLength: 6)
                Text(verbatim: countLabel)
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .fixedSize()
            }
            // One truncation layer over the full cwd: the row owns the only
            // middle ellipsis, and the count moved to the title line so the
            // parent folder keeps its width.
            pathLabel(workspace)
        }
    }

    /// Accessibility-size title block: the name gets the full text column and
    /// wraps instead of competing with fixed badges and the trailing 44pt
    /// controls. Selection, active state and the session count move below it.
    private func accessibilityTitleBlock(
        _ workspace: WorkspaceSummaryView,
        isSelected: Bool,
        isActive: Bool,
        countLabel: String
    ) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(verbatim: workspace.name)
                .font(.body.weight(.medium))
                .foregroundStyle(.primary)
                .lineLimit(3)
                .fixedSize(horizontal: false, vertical: true)
            if isSelected || isActive {
                HStack(spacing: 6) {
                    if isSelected {
                        Image(systemName: "checkmark")
                            .font(.caption.weight(.bold))
                            .foregroundStyle(Color.accentColor)
                            .accessibilityHidden(true)
                    }
                    if isActive {
                        activeCountCapsule(workspace)
                    }
                }
            }
            Text(verbatim: countLabel)
                .font(.caption2.monospacedDigit())
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            pathLabel(workspace)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func activeCountCapsule(_ workspace: WorkspaceSummaryView) -> some View {
        Text(verbatim: String.localizedStringWithFormat(
            NSLocalizedString(L10nKey.sessionsProjectsActiveCount.rawValue, comment: ""),
            Int64(workspace.activeCount)
        ))
        .font(.caption2.weight(.semibold))
        .foregroundStyle(Color.accentColor)
        .padding(.horizontal, 6)
        .padding(.vertical, 2)
        .background(Color.accentColor.opacity(0.12), in: Capsule())
        .fixedSize()
    }

    private func pathLabel(_ workspace: WorkspaceSummaryView) -> some View {
        Text(verbatim: WorkspaceAppearance.projectsPathLabel(workspace.cwd))
            .font(.caption)
            .foregroundStyle(.secondary)
            .lineLimit(1)
            .minimumScaleFactor(0.8)
            .truncationMode(.middle)
            .frame(maxWidth: .infinity, alignment: .leading)
    }
}
