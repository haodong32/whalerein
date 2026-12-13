// Session rows and relative time labels for the Agent/folder list.

import SwiftUI
import WhaleReinMobile

extension SessionListView {
    func sessionRow(_ session: SessionRow) -> some View {
        HStack(spacing: 8) {
            VStack(alignment: .leading, spacing: 2) {
                Text(verbatim: session.title)
                    .font(.body)
                    .lineLimit(1)
                Text(dateText(session.updatedAtUnixMs))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            Spacer(minLength: 6)
            sessionStatusBadge(session.status)
        }
        .accessibilityIdentifier("session.row.\(session.sessionId)")
    }

    @ViewBuilder
    func sessionStatusBadge(_ status: SessionStatus) -> some View {
        switch status {
        case .needsConfirmation:
            statusPill(
                label: L10n.sessionsNeedsConfirmation.key,
                symbol: "exclamationmark.circle.fill",
                tint: .orange,
                accessibilityId: "session.status.needsConfirmation"
            )
        case .running:
            statusPill(
                label: L10n.sessionsRunning.key,
                symbol: "circle.fill",
                tint: .accentColor,
                accessibilityId: "session.status.running"
            )
        case .queued:
            statusPill(
                label: L10n.sessionsQueued.key,
                symbol: "clock.fill",
                tint: .orange,
                accessibilityId: "session.status.queued"
            )
        case .unread:
            statusPill(
                label: L10n.sessionsUnread.key,
                symbol: "circle.fill",
                tint: .blue,
                accessibilityId: "session.status.unread"
            )
        case .idle:
            EmptyView()
        }
    }

    private func statusPill(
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

    func dateText(_ milliseconds: Int64) -> String {
        let date = Date(timeIntervalSince1970: TimeInterval(milliseconds) / 1000)
        if Date().timeIntervalSince(date) > 7 * 24 * 60 * 60 {
            return date.formatted(.dateTime.month(.abbreviated).day())
        }
        return date.formatted(.relative(presentation: .named))
    }

    var archivedEntry: some View {
        Section {
            Button {
                bridge.setShowsArchived(!(bridge.sessionList?.showsArchived ?? false))
            } label: {
                let title = bridge.sessionList?.showsArchived == true
                    ? L10n.sessionsHideArchived.key
                    : L10n.sessionsShowArchived.key
                HStack {
                    Label(title, systemImage: "archivebox")
                        .foregroundStyle(.primary)
                    Spacer()
                    Text(verbatim: "\(bridge.sessionList?.archivedCount ?? 0)")
                        .font(.callout.monospacedDigit())
                        .foregroundStyle(.secondary)
                }
            }
            .accessibilityIdentifier("sessions.archivedToggle")
        }
    }

}
