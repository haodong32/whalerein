// Session and project row rendering for the workbench.
//
// Rows render Core projections only: Agent and folder names come from
// `SessionRow.agentName` / `SessionRow.workspaceName`, never from parsing `cwd`.

import SwiftUI
import WhaleReinMobile

/// Relative timestamp labels shared by session and project rows.
enum SessionTimeLabel {
    static func text(_ milliseconds: Int64) -> String {
        let date = Date(timeIntervalSince1970: TimeInterval(milliseconds) / 1000)
        if Date().timeIntervalSince(date) > 7 * 24 * 60 * 60 {
            return date.formatted(.dateTime.month(.abbreviated).day())
        }
        return date.formatted(.relative(presentation: .named))
    }
}

/// One session row. `multiAgent` selects the `Agent · Folder` subtitle shape.
struct SessionRowCell: View {
    let row: SessionRow
    var multiAgent: Bool = false
    var showsContext: Bool = true

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(verbatim: title)
                    .font(.body.weight(.medium))
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                Spacer(minLength: 8)
                Text(verbatim: SessionTimeLabel.text(row.updatedAtUnixMs))
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.tertiary)
                    .lineLimit(1)
            }
            if subtitle != nil || row.status != .idle || !row.agentAvailable {
                HStack(alignment: .center, spacing: 8) {
                    if let subtitle {
                        Text(verbatim: subtitle)
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                        Spacer(minLength: 6)
                    }
                    if !row.agentAvailable {
                        Text(L10nKey.sessionsAgentOffline.key)
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(.secondary)
                    }
                    SessionStatusBadge(status: row.status)
                }
            }
        }
        .padding(.vertical, 3)
        .opacity(row.agentAvailable ? 1 : 0.55)
        .accessibilityIdentifier("session.row.\(row.sessionId)")
    }

    private var title: String {
        row.title.isEmpty ? L10nKey.sessionsCreateTitle.string : row.title
    }

    private var subtitle: String? {
        guard showsContext else { return nil }
        var parts: [String] = []
        if multiAgent, let agent = row.agentName, !agent.isEmpty {
            parts.append(agent)
        }
        if let folder = row.workspaceName, !folder.isEmpty {
            parts.append(folder)
        }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }
}

/// Navigation row with the shared fork/details affordances.
struct SessionNavigationRow: View {
    let row: SessionRow
    var multiAgent: Bool = false
    var showsContext: Bool = true
    let onSelect: (SessionRow) -> Void
    let onDetails: (SessionRow) -> Void
    let onFork: (SessionRow) -> Void

    var body: some View {
        NavigationLink(value: scopedId) {
            SessionRowCell(row: row, multiAgent: multiAgent, showsContext: showsContext)
        }
        .tag(scopedId)
        .simultaneousGesture(TapGesture().onEnded {
            onSelect(row)
        })
        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
            if row.canFork {
                Button {
                    onFork(row)
                } label: {
                    Label(L10nKey.sessionsForkAction.key, systemImage: "arrow.triangle.branch")
                }
                .tint(.indigo)
            }
        }
        .contextMenu {
            Button(L10nKey.sessionsDetailsTitle.key) { onDetails(row) }
            if row.canFork {
                Button(L10nKey.sessionsForkAction.key) { onFork(row) }
            }
        }
    }

    private var scopedId: String { "\(row.hostId)/\(row.sessionId)" }
}

/// Core-owned status badge for one session row.
struct SessionStatusBadge: View {
    let status: SessionStatus

    var body: some View {
        switch status {
        case .needsConfirmation:
            pill(
                label: L10nKey.sessionsNeedsConfirmation.key,
                symbol: "exclamationmark.circle.fill",
                tint: .orange,
                accessibilityId: "session.status.needsConfirmation"
            )
        case .running:
            HStack(spacing: 4) {
                ProgressView()
                    .controlSize(.mini)
                    .tint(.accentColor)
                    .frame(width: 10, height: 10)
                    .accessibilityHidden(true)
                Text(L10nKey.sessionsRunning.key)
                    .font(.caption2.weight(.medium))
                    .lineLimit(1)
            }
            .foregroundStyle(Color.accentColor)
            .padding(.horizontal, 7)
            .padding(.vertical, 3)
            .background(Color.accentColor.opacity(0.12), in: Capsule())
            .fixedSize()
            .accessibilityIdentifier("session.status.running")
        case .queued:
            pill(
                label: L10nKey.sessionsQueued.key,
                symbol: "clock.fill",
                tint: .orange,
                accessibilityId: "session.status.queued"
            )
        case .unread:
            HStack(spacing: 5) {
                Circle()
                    .fill(Color.blue)
                    .frame(width: 6, height: 6)
                    .accessibilityHidden(true)
                Text(L10nKey.sessionsUnread.key)
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(.blue)
                    .lineLimit(1)
            }
            .fixedSize()
            .accessibilityIdentifier("session.status.unread")
        case .idle:
            EmptyView()
        }
    }

    private func pill(
        label: LocalizedStringKey,
        symbol: String,
        tint: Color,
        accessibilityId: String
    ) -> some View {
        HStack(spacing: 4) {
            Image(systemName: symbol)
                .font(.system(size: 7))
            Text(label)
                .font(.caption2.weight(.medium))
                .lineLimit(1)
        }
        .foregroundStyle(tint)
        .padding(.horizontal, 7)
        .padding(.vertical, 3)
        .background(tint.opacity(0.12), in: Capsule())
        .fixedSize()
        .accessibilityIdentifier(accessibilityId)
    }
}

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
