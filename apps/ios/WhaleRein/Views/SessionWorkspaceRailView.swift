// Scheme A top Workspace Rail: smart Top-N ranked project pills on the left
// (with temporary pinning for a cold selected directory) plus a permanently
// fixed trailing Projects Directory button (`folder` + count).
//
// All deduplication, ranking, and Top-N slicing live in `WorkspaceAppearance`
// inside `SessionListPresentation.swift`; this view is a pure renderer.

import SwiftUI
import WhaleReinMobile

/// Smart Top-N horizontal Workspace Rail with a permanently fixed trailing
/// directory anchor button so large workspace counts never push the directory
/// button off-screen.
struct SessionWorkspaceRailView: View {
    let workspaces: [WorkspaceSummaryView]
    let selectedCwd: String?
    let pinnedCwds: Set<String>
    var needsConfirmationCwds: Set<String> = []
    let onSelectCwd: (String?) -> Void
    let onOpenDirectory: () -> Void

    @State private var showsLeadingFade = false
    @ScaledMetric(relativeTo: .subheadline) private var maxPillTextWidth: CGFloat = 118

    private static let allScrollId = "__all__"

    private var slice: WorkspaceRailSlice {
        WorkspaceAppearance.railSlice(
            from: workspaces,
            selectedCwd: selectedCwd,
            pinnedCwds: pinnedCwds
        )
    }

    var body: some View {
        let currentSlice = slice
        HStack(spacing: 6) {
            ScrollViewReader { proxy in
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 6) {
                        allPill
                            .id(Self.allScrollId)
                        ForEach(currentSlice.displayed, id: \.cwd) { workspace in
                            workspacePill(
                                workspace,
                                isColdTemporary: currentSlice.coldSelectedCwd == workspace.cwd
                            )
                            .id(workspace.cwd)
                        }
                    }
                    .padding(.vertical, 2)
                    .padding(.trailing, currentSlice.showsDirectoryAnchor ? 18 : 2)
                }
                .onChange(of: selectedCwd) { _, newValue in
                    withAnimation(.easeInOut(duration: 0.2)) {
                        proxy.scrollTo(newValue ?? Self.allScrollId, anchor: .center)
                    }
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
                    if currentSlice.showsDirectoryAnchor {
                        LinearGradient(
                            colors: [Color.clear, Color(.systemGroupedBackground)],
                            startPoint: .leading,
                            endPoint: .trailing
                        )
                        .frame(width: 22)
                        .allowsHitTesting(false)
                    }
                }
            }

            if currentSlice.showsDirectoryAnchor {
                directoryAnchorButton(totalCount: currentSlice.totalCount)
            }
        }
        .accessibilityIdentifier("sessions.workspaceRail")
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
                .padding(.vertical, 7)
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
        let needsConfirmation = needsConfirmationCwds.contains(workspace.cwd)
        return Button {
            onSelectCwd(isSelected ? nil : workspace.cwd)
        } label: {
            HStack(spacing: 5) {
                if needsConfirmation {
                    Circle()
                        .fill(Color.orange)
                        .frame(width: 6, height: 6)
                        .accessibilityHidden(true)
                } else if workspace.activeCount > 0 {
                    Circle()
                        .fill(isSelected ? Color(.systemBackground) : Color.accentColor)
                        .frame(width: 6, height: 6)
                        .accessibilityHidden(true)
                }
                if isPinned {
                    Image(systemName: "star.fill")
                        .font(.caption2)
                        .foregroundStyle(isSelected ? Color(.systemBackground).opacity(0.85) : Color.orange)
                        .accessibilityHidden(true)
                }
                Text(verbatim: workspace.name)
                    .font(.subheadline.weight(isSelected ? .semibold : .medium))
                    .lineLimit(1)
                    .truncationMode(.tail)
                    .frame(maxWidth: maxPillTextWidth, alignment: .leading)
                if isColdTemporary {
                    Image(systemName: "xmark")
                        .font(.caption2.weight(.bold))
                        .opacity(0.75)
                        .accessibilityHidden(true)
                }
            }
            .padding(.horizontal, 11)
            .padding(.vertical, 7)
            .foregroundStyle(isSelected ? Color(.systemBackground) : Color.primary)
            .background(
                isSelected ? Color.primary : Color(.secondarySystemFill),
                in: Capsule()
            )
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityValue(pillAccessibilityValue(
            workspace: workspace,
            isPinned: isPinned,
            needsConfirmation: needsConfirmation
        ))
        .accessibilityAddTraits(isSelected ? .isSelected : [])
        .accessibilityIdentifier("sessions.workspace.\(workspace.cwd)")
    }

    private func pillAccessibilityValue(
        workspace: WorkspaceSummaryView,
        isPinned: Bool,
        needsConfirmation: Bool
    ) -> Text {
        var parts: [String] = []
        if needsConfirmation {
            parts.append(L10nKey.sessionsNeedsConfirmation.string)
        } else if workspace.activeCount > 0 {
            parts.append(String.localizedStringWithFormat(
                NSLocalizedString(L10nKey.sessionsProjectsActiveCount.rawValue, comment: ""),
                Int64(workspace.activeCount)
            ))
        }
        if isPinned {
            parts.append(L10nKey.sessionsProjectsPinned.string)
        }
        return Text(verbatim: parts.joined(separator: ", "))
    }

    private func directoryAnchorButton(totalCount: Int) -> some View {
        Button(action: onOpenDirectory) {
            HStack(spacing: 5) {
                Image(systemName: "folder")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(Color.accentColor)
                    .accessibilityHidden(true)
                Text(verbatim: "\(totalCount)")
                    .font(.caption.weight(.semibold).monospacedDigit())
                    .foregroundStyle(.primary)
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 7)
            .background(Color(.secondarySystemGroupedBackground), in: Capsule())
            .overlay(
                Capsule()
                    .strokeBorder(Color(.separator).opacity(0.45), lineWidth: 0.5)
            )
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(L10n.sessionsModeProjects.key))
        .accessibilityValue(Text(verbatim: "\(totalCount)"))
        .accessibilityIdentifier("sessions.workspace.directory")
    }
}
