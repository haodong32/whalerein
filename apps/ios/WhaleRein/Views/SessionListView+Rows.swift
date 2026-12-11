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
            if session.running {
                Circle()
                    .fill(Color.accentColor)
                    .frame(width: 7, height: 7)
                    .accessibilityLabel(Text(L10n.sessionsRunning.key))
            } else if session.queuedPrompts > 0 {
                Circle()
                    .fill(Color.orange)
                    .frame(width: 7, height: 7)
                    .accessibilityLabel(Text(L10n.sessionsQueued.key))
            }
        }
        .accessibilityIdentifier("session.row.\(session.sessionId)")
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
