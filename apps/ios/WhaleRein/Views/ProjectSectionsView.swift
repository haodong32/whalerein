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
            Text(verbatim: String.localizedStringWithFormat(
                NSLocalizedString(L10nKey.sessionsProjectCount.rawValue, comment: ""),
                Int64(project.sessionCount)
            ))
                .font(.callout.monospacedDigit())
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("sessions.project.\(project.cwd)")
    }
}

/// Target pushed onto the sidebar's own `NavigationStack` when a project row is
/// tapped. Using a `Button` + `.navigationDestination(item:)` keeps the project
/// drill-down inside the sidebar column instead of triggering
/// `NavigationSplitView`'s `detail` column (which showed the empty placeholder).
struct ProjectDrillDownTarget: Identifiable, Hashable {
    let hostId: String
    let project: WorkspaceSummaryView
    let agentName: String?

    var id: String { "\(hostId)/\(agentName ?? "")/\(project.cwd)" }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.hostId == rhs.hostId
            && lhs.project.cwd == rhs.project.cwd
            && lhs.agentName == rhs.agentName
    }

    func hash(into hasher: inout Hasher) {
        hasher.combine(hostId)
        hasher.combine(project.cwd)
        hasher.combine(agentName)
    }
}

/// Destination wrapper for a pushed project drill-down so the route value stays
/// a pure `Hashable` model.
struct ProjectDrillDownDestinationView: View {
    let target: ProjectDrillDownTarget
    let bridge: AppStateBridge
    @Binding var selectedId: String?
    @Binding var activeProjectScopeCwd: String?
    let onSelect: (SessionRow) -> Void
    let onDetails: (SessionRow) -> Void
    let onFork: (SessionRow) -> Void
    let onCreate: (SessionCreateContext) -> Void

    var body: some View {
        ProjectSessionsView(
            hostId: target.hostId,
            project: target.project,
            agentName: target.agentName,
            bridge: bridge,
            selectedId: $selectedId,
            activeProjectScopeCwd: $activeProjectScopeCwd,
            onSelect: onSelect,
            onDetails: onDetails,
            onFork: onFork,
            onCreate: {
                onCreate(SessionCreateContext(
                    hostId: target.hostId,
                    agentId: target.project.instanceId,
                    cwd: target.project.cwd
                ))
            }
        )
    }
}

/// Projects-mode rows, grouped by Agent only when Core reports a Multi-Agent
/// Host with no active Agent filter.
struct ProjectSectionsView: View {
    let sections: [SessionProjectSectionView]
    let bridge: AppStateBridge
    let hostId: String
    /// The empty-computer action mirrors the toolbar: available only when the
    /// Host can create sessions and is online.
    let canCreateEmpty: Bool
    let onOpenProject: (ProjectDrillDownTarget) -> Void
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
        Button {
            onOpenProject(
                ProjectDrillDownTarget(
                    hostId: hostId,
                    project: project,
                    agentName: agentName
                )
            )
        } label: {
            HStack(spacing: 8) {
                SessionProjectRow(project: project)
                Image(systemName: "chevron.right")
                    .font(.footnote.weight(.semibold))
                    .foregroundStyle(.tertiary)
                    .accessibilityHidden(true)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("sessions.project.link.\(project.cwd)")
    }
}
