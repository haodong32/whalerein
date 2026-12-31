// Scheme A top Workspace Rail: smart Top-5 ranked project pills on the left
// (with temporary pinning for a cold selected directory) plus a permanently
// fixed trailing Projects Directory button (`folder` + count).

import SwiftUI
import WhaleReinMobile

/// Path formatting and deduplication helpers shared by the workspace rail,
/// matching-projects search strip, and projects directory sheet.
enum WorkspaceAppearance {
    /// Merge multi-Agent workspace entries sharing the same `cwd` so a folder
    /// used by multiple Agents appears once with combined session/active counts
    /// and never collides on `ForEach(..., id: \.cwd)`.
    static func deduplicatedByCwd(_ workspaces: [WorkspaceSummaryView]) -> [WorkspaceSummaryView] {
        var order: [String] = []
        var merged: [String: WorkspaceSummaryView] = [:]
        for item in workspaces {
            if let existing = merged[item.cwd] {
                let newer = item.latestUpdatedAtUnixMs > existing.latestUpdatedAtUnixMs
                let preferIncomingInstance =
                    (item.activeCount > 0 && existing.activeCount == 0) || newer
                merged[item.cwd] = WorkspaceSummaryView(
                    cwd: existing.cwd,
                    name: existing.name.isEmpty ? item.name : existing.name,
                    instanceId: preferIncomingInstance ? item.instanceId : existing.instanceId,
                    sessionCount: existing.sessionCount + item.sessionCount,
                    activeCount: existing.activeCount + item.activeCount,
                    latestUpdatedAtUnixMs: max(existing.latestUpdatedAtUnixMs, item.latestUpdatedAtUnixMs)
                )
            } else {
                order.append(item.cwd)
                merged[item.cwd] = item
            }
        }
        return order.compactMap { merged[$0] }
    }

    /// Compact disambiguated path showing the last two components (e.g.
    /// `.../workspace/whalerein`) so worktrees and similarly named folders stay
    /// distinguishable on narrow screens.
    static func shortPath(_ raw: String) -> String {
        let parts = raw.split(whereSeparator: { $0 == "/" || $0 == "\\" })
        guard parts.count > 2 else { return raw }
        return ".../\(parts[parts.count - 2])/\(parts[parts.count - 1])"
    }
}

/// Lightweight local persistence for user-pinned project directories.
enum WorkspacePinStorage {
    static let appStorageKey = "sessions.pinnedWorkspaces.v1"

    static func decode(_ raw: String) -> Set<String> {
        guard !raw.isEmpty else { return [] }
        return Set(raw.split(separator: "\n").map(String.init))
    }

    static func encode(_ cwds: Set<String>) -> String {
        cwds.sorted().joined(separator: "\n")
    }
}

/// Smart Top-N horizontal Workspace Rail with a permanently fixed trailing
/// directory anchor button so large workspace counts never push the directory
/// button off-screen.
struct SessionWorkspaceRailView: View {
    let workspaces: [WorkspaceSummaryView]
    let selectedCwd: String?
    let pinnedCwds: Set<String>
    let onSelectCwd: (String?) -> Void
    let onOpenDirectory: () -> Void

    private static let defaultLimit = 5
    private static let maxPinnedLimit = 10
    @State private var showsLeadingFade = false

    private var uniqueWorkspaces: [WorkspaceSummaryView] {
        WorkspaceAppearance.deduplicatedByCwd(workspaces)
    }

    private var railLimit: Int {
        let pinnedCount = uniqueWorkspaces.filter { pinnedCwds.contains($0.cwd) }.count
        return min(Self.maxPinnedLimit, max(Self.defaultLimit, pinnedCount))
    }

    private var showsDirectoryAnchor: Bool {
        uniqueWorkspaces.count > railLimit
    }

    var body: some View {
        HStack(spacing: 6) {
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    allPill
                    ForEach(displayedWorkspaces, id: \.cwd) { workspace in
                        workspacePill(
                            workspace,
                            isColdTemporary: isColdSelected(workspace)
                        )
                    }
                }
                .padding(.vertical, 2)
                .padding(.trailing, showsDirectoryAnchor ? 18 : 2)
            }
            .onScrollGeometryChange(for: Bool.self) { geometry in
                geometry.contentOffset.x > 4
            } action: { _, scrolled in
                if showsLeadingFade != scrolled {
                    withAnimation(.easeInOut(duration: 0.15)) {
                        showsLeadingFade = scrolled
                    }
                }
            }
            .overlay(alignment: .leading) {
                if showsLeadingFade {
                    LinearGradient(
                        colors: [Color(.systemGroupedBackground), Color.clear],
                        startPoint: .leading,
                        endPoint: .trailing
                    )
                    .frame(width: 20)
                    .allowsHitTesting(false)
                }
            }
            .overlay(alignment: .trailing) {
                if showsDirectoryAnchor {
                    LinearGradient(
                        colors: [Color.clear, Color(.systemGroupedBackground)],
                        startPoint: .leading,
                        endPoint: .trailing
                    )
                    .frame(width: 22)
                    .allowsHitTesting(false)
                }
            }

            if showsDirectoryAnchor {
                directoryAnchorButton
            }
        }
        .accessibilityIdentifier("sessions.workspaceRail")
    }

    private var rankedWorkspaces: [WorkspaceSummaryView] {
        uniqueWorkspaces.sorted { lhs, rhs in
            let leftRank = priorityRank(lhs)
            let rightRank = priorityRank(rhs)
            if leftRank != rightRank { return leftRank < rightRank }
            if lhs.latestUpdatedAtUnixMs != rhs.latestUpdatedAtUnixMs {
                return lhs.latestUpdatedAtUnixMs > rhs.latestUpdatedAtUnixMs
            }
            return lhs.name.localizedCaseInsensitiveCompare(rhs.name) == .orderedAscending
        }
    }

    private var topWorkspaces: [WorkspaceSummaryView] {
        Array(rankedWorkspaces.prefix(railLimit))
    }

    private var displayedWorkspaces: [WorkspaceSummaryView] {
        guard let selectedCwd,
              let selected = uniqueWorkspaces.first(where: { $0.cwd == selectedCwd }),
              !topWorkspaces.contains(where: { $0.cwd == selectedCwd })
        else {
            return topWorkspaces
        }
        return [selected] + topWorkspaces.prefix(max(0, railLimit - 1))
    }

    private func isColdSelected(_ workspace: WorkspaceSummaryView) -> Bool {
        selectedCwd == workspace.cwd && !topWorkspaces.contains(where: { $0.cwd == workspace.cwd })
    }

    private func priorityRank(_ workspace: WorkspaceSummaryView) -> Int {
        if workspace.activeCount > 0 { return 0 }
        if pinnedCwds.contains(workspace.cwd) { return 1 }
        return 2
    }

    private var allPill: some View {
        let isSelected = selectedCwd == nil
        return Button {
            onSelectCwd(nil)
        } label: {
            Text(L10nKey.sessionsFilterAll.key)
                .font(.subheadline.weight(isSelected ? .semibold : .medium))
                .lineLimit(1)
                .padding(.horizontal, 12)
                .padding(.vertical, 6)
                .foregroundStyle(isSelected ? Color(.systemBackground) : Color.primary)
                .background(
                    isSelected ? Color.primary : Color(.secondarySystemFill),
                    in: Capsule()
                )
                .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(isSelected ? .isSelected : [])
        .accessibilityIdentifier("sessions.workspace.all")
    }

    private func workspacePill(
        _ workspace: WorkspaceSummaryView,
        isColdTemporary: Bool
    ) -> some View {
        let isSelected = selectedCwd == workspace.cwd
        let isPinned = pinnedCwds.contains(workspace.cwd)
        return Button {
            onSelectCwd(isSelected ? nil : workspace.cwd)
        } label: {
            HStack(spacing: 5) {
                if workspace.activeCount > 0 {
                    Circle()
                        .fill(Color.green)
                        .frame(width: 6, height: 6)
                        .accessibilityHidden(true)
                }
                if isPinned {
                    Image(systemName: "star.fill")
                        .font(.system(size: 9))
                        .foregroundStyle(isSelected ? Color(.systemBackground).opacity(0.85) : Color.orange)
                        .accessibilityHidden(true)
                }
                Text(verbatim: workspace.name)
                    .font(.subheadline.weight(isSelected ? .semibold : .medium))
                    .lineLimit(1)
                    .frame(maxWidth: 118, alignment: .leading)
                    .fixedSize(horizontal: true, vertical: false)
                if isColdTemporary {
                    Image(systemName: "xmark")
                        .font(.caption2.weight(.bold))
                        .opacity(0.75)
                }
            }
            .padding(.horizontal, 11)
            .padding(.vertical, 6)
            .foregroundStyle(isSelected ? Color(.systemBackground) : Color.primary)
            .background(
                isSelected ? Color.primary : Color(.secondarySystemFill),
                in: Capsule()
            )
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(isSelected ? .isSelected : [])
        .accessibilityIdentifier("sessions.workspace.\(workspace.cwd)")
    }

    private var directoryAnchorButton: some View {
        Button(action: onOpenDirectory) {
            HStack(spacing: 5) {
                Image(systemName: "folder")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(Color.accentColor)
                Text(verbatim: "\(uniqueWorkspaces.count)")
                    .font(.caption.weight(.semibold).monospacedDigit())
                    .foregroundStyle(.primary)
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .background(Color(.secondarySystemGroupedBackground), in: Capsule())
            .overlay(
                Capsule()
                    .strokeBorder(Color(.separator).opacity(0.45), lineWidth: 0.5)
            )
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(L10n.sessionsModeProjects.key))
        .accessibilityIdentifier("sessions.workspace.directory")
    }
}
