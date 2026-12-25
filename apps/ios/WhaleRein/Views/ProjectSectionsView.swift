// Projects-mode list: project rows grouped by Agent only when Core reports a
// Multi-Agent Host with no active Agent filter, plus the empty-computer state.
//
// The sections arrive already grouped and ordered by Core's
// `SessionListSnapshot.projectSections`; this view renders that projection and
// offers the create/select actions.

import SwiftUI
import WhaleReinMobile

/// One project row in Projects mode.
struct SessionProjectRow: View {
    let project: WorkspaceSummaryView

    var body: some View {
        HStack(alignment: .center, spacing: 12) {
            Image(systemName: "folder")
                .font(.body)
                .foregroundStyle(.secondary)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    Text(verbatim: project.name)
                        .font(.body.weight(.medium))
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                    if project.activeCount > 0 {
                        Text(L10nKey.sessionsProjectActive.key)
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(.green)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Color.green.opacity(0.14), in: Capsule())
                            .fixedSize()
                            .accessibilityIdentifier("sessions.project.active")
                    }
                }
                HStack(spacing: 5) {
                    Text(verbatim: project.cwd)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Text(verbatim: "·")
                        .font(.caption)
                        .foregroundStyle(.tertiary)
                    Text(verbatim: SessionTimeLabel.text(project.latestUpdatedAtUnixMs))
                        .font(.caption)
                        .foregroundStyle(.tertiary)
                        .lineLimit(1)
                }
            }
            Spacer(minLength: 6)
            Text(verbatim: String(format: L10nKey.sessionsProjectCount.string, Int64(project.sessionCount)))
                .font(.callout.monospacedDigit())
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("sessions.project.\(project.cwd)")
    }
}

/// Projects-mode rows, grouped by Agent only when Core reports a Multi-Agent
/// Host with no active Agent filter.
struct ProjectSectionsView: View {
    let sections: [SessionProjectSectionView]
    let bridge: AppStateBridge
    @Binding var selectedId: String?
    /// Workspace scope the pushed drill-down owns; the root uses it to tell a
    /// live project scope from a late dispatch after the drill-down popped.
    @Binding var activeProjectScopeCwd: String?
    let hostId: String
    /// The empty-computer action mirrors the toolbar: available only when the
    /// Host can create sessions and is online.
    let canCreateEmpty: Bool
    let onSelect: (SessionRow) -> Void
    let onDetails: (SessionRow) -> Void
    let onFork: (SessionRow) -> Void
    let onCreate: (WorkspaceSummaryView) -> Void
    let onCreateEmpty: () -> Void

    @ViewBuilder
    var body: some View {
        if sections.allSatisfy(\.projects.isEmpty) {
            if case .sessionsWithoutProjects = Self.emptyPresentation(
                filterActive: bridge.agentFilter != nil || bridge.cwdFilter != nil,
                sessionsExist: !bridge.sessionRows.isEmpty
            ) {
                Section {
                    emptyComputerState(hasSessions: true)
                        .listRowBackground(Color.clear)
                }
            }
        } else {
            ForEach(sections, id: \.id) { section in
                Section {
                    ForEach(section.projects, id: \.cwd) { project in
                        projectLink(project, agentName: section.agent?.name)
                    }
                } header: {
                    if let agent = section.agent {
                        HStack(spacing: 7) {
                            if !agent.isOnline {
                                Circle()
                                    .fill(Color(.tertiaryLabel))
                                    .frame(width: 6, height: 6)
                                    .accessibilityHidden(true)
                            }
                            Text(verbatim: agent.name)
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(agent.isOnline ? Color(.label) : .secondary)
                            Spacer()
                            if !agent.isOnline {
                                Text(L10nKey.sessionsAgentOffline.key)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                        .textCase(nil)
                        .accessibilityIdentifier("sessions.agent.\(agent.agentId)")
                    }
                }
            }
        }
    }

    private func emptyComputerState(hasSessions: Bool) -> some View {
        // `hasSessions` comes from the shared empty-presentation decision:
        // Core skips sessions without a working directory when it groups
        // workspaces, so "no projects" can coexist with sessions on the Host.
        return ContentUnavailableView {
            Label(
                hasSessions
                    ? L10nKey.sessionsEmptyNoProjects.key
                    : L10nKey.sessionsEmptyComputer.key,
                systemImage: hasSessions ? "folder" : "bubble.left.and.bubble.right"
            )
        } actions: {
            if canCreateEmpty {
                Button(L10nKey.sessionsCreateTitle.key) {
                    onCreateEmpty()
                }
                .buttonStyle(.borderedProminent)
                .accessibilityIdentifier("sessions.emptyComputer.create")
            }
        }
        .accessibilityIdentifier("sessions.emptyComputer")
    }

    private func projectLink(_ project: WorkspaceSummaryView, agentName: String?) -> some View {
        NavigationLink {
            ProjectSessionsView(
                hostId: hostId,
                project: project,
                agentName: agentName,
                bridge: bridge,
                selectedId: $selectedId,
                activeProjectScopeCwd: $activeProjectScopeCwd,
                onSelect: onSelect,
                onDetails: onDetails,
                onFork: onFork,
                onCreate: { onCreate(project) }
            )
        } label: {
            SessionProjectRow(project: project)
        }
        .accessibilityIdentifier("sessions.project.link.\(project.cwd)")
    }
}
