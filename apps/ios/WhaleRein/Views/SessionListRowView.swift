// Attention-first session row rendering: subtle amber accent for
// NeedsConfirmation, queued count on Running, Apple Mail-style unread dot,
// and chevron-free modern list layout.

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

/// One session row. `multiAgent` adds the Agent name alongside the folder;
/// `showsWorkspaceName` hides the folder name when already scoped to one workspace.
struct SessionRowCell: View {
    let row: SessionRow
    var multiAgent: Bool = false
    var showsWorkspaceName: Bool = true

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(verbatim: title)
                    .font(.body.weight(titleWeight))
                    .foregroundStyle(row.archived ? .secondary : .primary)
                    .lineLimit(1)
                Spacer(minLength: 8)
                Text(verbatim: SessionTimeLabel.text(row.updatedAtUnixMs))
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            .overlay(alignment: .leading) {
                if row.status == .unread {
                    Circle()
                        .fill(Color.accentColor)
                        .frame(width: 7, height: 7)
                        .offset(x: -12)
                        .accessibilityLabel(Text(L10nKey.sessionsUnread.key))
                }
            }

            if showsSecondRow {
                HStack(alignment: .center, spacing: 6) {
                    if let workspaceName = visibleWorkspaceName {
                        Text(verbatim: workspaceName)
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                    if let agentLabel = visibleAgentLabel {
                        if visibleWorkspaceName != nil {
                            Text(verbatim: "·")
                                .font(.subheadline)
                                .foregroundStyle(.tertiary)
                                .accessibilityHidden(true)
                        }
                        Text(verbatim: agentLabel)
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                    if row.archived {
                        if visibleWorkspaceName != nil || visibleAgentLabel != nil {
                            Text(verbatim: "·")
                                .font(.subheadline)
                                .foregroundStyle(.tertiary)
                                .accessibilityHidden(true)
                        }
                        Image(systemName: "archivebox")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .accessibilityLabel(Text(L10nKey.sessionsArchivedOnly.key))
                    }
                    Spacer(minLength: 6)
                    if !row.agentAvailable {
                        Text(L10nKey.sessionsAgentOffline.key)
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(.secondary)
                    }
                    if row.hasFailedSend {
                        HStack(spacing: 4) {
                            Image(systemName: "exclamationmark.circle.fill")
                                .font(.caption2)
                                .accessibilityHidden(true)
                            Text(L10nKey.sessionsReceiptFailed.key)
                                .font(.caption2.weight(.semibold))
                                .lineLimit(1)
                        }
                        .foregroundStyle(Color.red)
                        .padding(.horizontal, 7)
                        .padding(.vertical, 3)
                        .background(Color.red.opacity(0.12), in: Capsule())
                        .fixedSize()
                        .accessibilityIdentifier("session.status.sendFailed")
                    }
                    SessionStatusBadge(
                        status: row.status,
                        queuedPrompts: row.queuedPrompts
                    )
                }
            }
        }
        .overlay(alignment: .leading) {
            if row.status == .needsConfirmation {
                RoundedRectangle(cornerRadius: 2, style: .continuous)
                    .fill(Color.orange)
                    .frame(width: 3)
                    .padding(.vertical, 2)
                    .offset(x: -11)
                    .accessibilityHidden(true)
            }
        }
        .padding(.vertical, 3)
        .opacity(row.agentAvailable ? 1 : 0.55)
    }

    private var title: String {
        row.title.isEmpty ? L10nKey.sessionsCreateTitle.string : row.title
    }

    private var titleWeight: Font.Weight {
        switch row.status {
        case .needsConfirmation, .running, .unread:
            return .semibold
        case .queued, .idle:
            return .regular
        }
    }

    private var visibleWorkspaceName: String? {
        guard showsWorkspaceName, let folder = row.workspaceName, !folder.isEmpty else { return nil }
        return folder
    }

    private var visibleAgentLabel: String? {
        guard multiAgent, let agent = row.agentName, !agent.isEmpty else { return nil }
        return agent
    }

    private var showsStatusBadge: Bool {
        switch row.status {
        case .needsConfirmation, .running, .queued:
            return true
        case .unread, .idle:
            return false
        }
    }

    private var showsSecondRow: Bool {
        visibleWorkspaceName != nil
            || visibleAgentLabel != nil
            || row.archived
            || showsStatusBadge
            || !row.agentAvailable
            || row.hasFailedSend
    }
}

/// Chevron-free navigation row with the shared fork/details affordances.
struct SessionNavigationRow: View {
    let row: SessionRow
    var multiAgent: Bool = false
    var showsWorkspaceName: Bool = true
    let onSelect: (SessionRow) -> Void
    let onDetails: (SessionRow) -> Void
    let onFork: (SessionRow) -> Void

    var body: some View {
        SessionRowCell(row: row, multiAgent: multiAgent, showsWorkspaceName: showsWorkspaceName)
            .contentShape(Rectangle())
            .accessibilityElement(children: .combine)
            .accessibilityAddTraits(.isButton)
            .accessibilityIdentifier("session.row.\(row.sessionId)")
            .background {
                NavigationLink(value: scopedId) { EmptyView() }
                    .opacity(0)
                    .accessibilityHidden(true)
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
    var queuedPrompts: UInt32 = 0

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
                    .font(.caption2.weight(.semibold))
                    .lineLimit(1)
                if queuedPrompts > 0 {
                    Text(verbatim: "· \(queuedPrompts)")
                        .font(.caption2.weight(.semibold).monospacedDigit())
                        .lineLimit(1)
                        .accessibilityHidden(true)
                }
            }
            .foregroundStyle(Color.accentColor)
            .padding(.horizontal, 7)
            .padding(.vertical, 3)
            .background(Color.accentColor.opacity(0.12), in: Capsule())
            .fixedSize()
            .accessibilityElement(children: .combine)
            .accessibilityValue(
                queuedPrompts > 0
                    ? Text(verbatim: "\(queuedPrompts) \(L10nKey.sessionsQueued.string)")
                    : Text("")
            )
            .accessibilityIdentifier("session.status.running")
        case .queued:
            pill(
                label: L10nKey.sessionsQueued.key,
                symbol: "clock.fill",
                tint: .indigo,
                accessibilityId: "session.status.queued"
            )
        case .unread, .idle:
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
                .font(.caption2)
                .accessibilityHidden(true)
            Text(label)
                .font(.caption2.weight(.semibold))
                .lineLimit(1)
        }
        .foregroundStyle(tint)
        .padding(.horizontal, 7)
        .padding(.vertical, 3)
        .background(tint.opacity(0.14), in: Capsule())
        .fixedSize()
        .accessibilityIdentifier(accessibilityId)
    }
}
