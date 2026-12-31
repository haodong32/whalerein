// Searchable & pinnable Projects Directory sheet opened from the fixed
// trailing folder anchor on the Workspace Rail.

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
                        Image(systemName: "xmark.circle.fill")
                            .foregroundStyle(.secondary)
                    }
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
        WorkspaceAppearance.deduplicatedByCwd(workspaces).sorted { lhs, rhs in
            let leftActive = lhs.activeCount > 0 ? 0 : (pinnedCwds.contains(lhs.cwd) ? 1 : 2)
            let rightActive = rhs.activeCount > 0 ? 0 : (pinnedCwds.contains(rhs.cwd) ? 1 : 2)
            if leftActive != rightActive { return leftActive < rightActive }
            if lhs.latestUpdatedAtUnixMs != rhs.latestUpdatedAtUnixMs {
                return lhs.latestUpdatedAtUnixMs > rhs.latestUpdatedAtUnixMs
            }
            return lhs.name.localizedCaseInsensitiveCompare(rhs.name) == .orderedAscending
        }
    }

    private var filteredWorkspaces: [WorkspaceSummaryView] {
        let query = filterText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !query.isEmpty else { return sortedWorkspaces }
        return sortedWorkspaces.filter {
            $0.name.lowercased().contains(query) || $0.cwd.lowercased().contains(query)
        }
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

        return HStack(spacing: 12) {
            Button {
                onSelectCwd(isSelected ? nil : workspace.cwd)
                dismiss()
            } label: {
                HStack(spacing: 10) {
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

                    VStack(alignment: .leading, spacing: 2) {
                        HStack(spacing: 6) {
                            Text(verbatim: workspace.name)
                                .font(.body.weight(.medium))
                                .foregroundStyle(.primary)
                                .lineLimit(1)
                            if workspace.activeCount > 0 {
                                Text(verbatim: String.localizedStringWithFormat(
                                    NSLocalizedString(L10nKey.sessionsProjectsActiveCount.rawValue, comment: ""),
                                    Int64(workspace.activeCount)
                                ))
                                    .font(.caption2.weight(.semibold))
                                    .foregroundStyle(.orange)
                                    .padding(.horizontal, 6)
                                    .padding(.vertical, 2)
                                    .background(Color.orange.opacity(0.14), in: Capsule())
                                    .fixedSize()
                            }
                        }
                        HStack(spacing: 4) {
                            Text(verbatim: WorkspaceAppearance.shortPath(workspace.cwd))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                                .truncationMode(.middle)
                            Text(verbatim: "·")
                                .font(.caption)
                                .foregroundStyle(.tertiary)
                            Text(verbatim: "\(workspace.sessionCount)")
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.tertiary)
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            HStack(spacing: 6) {
                Button {
                    onTogglePin(workspace.cwd)
                } label: {
                    Image(systemName: isPinned ? "star.fill" : "star")
                        .font(.footnote)
                        .foregroundStyle(isPinned ? .orange : Color(.tertiaryLabel))
                        .frame(width: 28, height: 28)
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("projectsSheet.pin.\(workspace.cwd)")

                if canCreate {
                    Button {
                        dismiss()
                        onCreateInWorkspace(workspace)
                    } label: {
                        Image(systemName: "plus")
                            .font(.caption.weight(.bold))
                            .foregroundStyle(Color.accentColor)
                            .frame(width: 28, height: 28)
                            .background(Color(.secondarySystemFill), in: Circle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("projectsSheet.create.\(workspace.cwd)")
                }
            }
        }
        .listRowBackground(isSelected ? Color.accentColor.opacity(0.08) : Color(.secondarySystemGroupedBackground))
        .accessibilityIdentifier("projectsSheet.row.\(workspace.cwd)")
    }
}
