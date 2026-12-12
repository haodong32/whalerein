// Session-scoped management sheets opened from the conversation title or list.

import SwiftUI
import WhaleReinMobile

extension RootView {
    func summary(for active: AppRuntime.ActiveConversation) -> SessionSummary? {
        if let row = app.bridge?.sessionRows.first(where: {
            $0.hostId == active.hostId && $0.sessionId == active.sessionId
        }) {
            return summary(for: row)
        }
        return SessionRow(
            hostId: active.hostId,
            sessionId: active.sessionId,
            title: active.title,
            cwd: "",
            createdAtUnixMs: 0,
            updatedAtUnixMs: 0,
            running: app.bridge?.conversation?.running ?? false,
            agentAvailable: app.bridge?.conversation?.availability == .live,
            blank: false,
            archived: false,
            queuedPrompts: UInt32(app.bridge?.conversation?.queue?.items.count ?? 0),
            instanceId: "",
            canFork: app.bridge?.conversation?.composer.canFork ?? false
        )
    }

    func summary(for row: SessionRow) -> SessionSummary {
        SessionRow(
            hostId: row.hostId,
            sessionId: row.sessionId,
            title: row.title,
            cwd: row.cwd,
            createdAtUnixMs: row.createdAtUnixMs,
            updatedAtUnixMs: row.updatedAtUnixMs,
            running: row.running,
            agentAvailable: row.agentAvailable,
            blank: row.blank,
            archived: row.archived,
            queuedPrompts: row.queuedPrompts,
            instanceId: row.instanceId,
            canFork: row.canFork
        )
    }

    var createTargetHostId: String? {
        app.conversation?.hostId ?? app.selectedHostId ?? app.bridge?.hosts.first?.hostId
    }

    @ToolbarContentBuilder
    var conversationToolbar: some ToolbarContent {
        if let hostId = createTargetHostId, app.bridge?.canCreateSession(hostId: hostId) == true {
            ToolbarItem(placement: .topBarTrailing) {
                Button {
                    showsCreate = true
                } label: {
                    Image(systemName: "square.and.pencil")
                }
                .accessibilityLabel(Text(L10n.sessionsCreateTitle.key))
                .accessibilityIdentifier("conversation.create")
            }
        }
    }
}

enum ConversationManagement: Identifiable {
    case details(SessionSummary)
    case fork(SessionSummary)

    var id: String {
        switch self {
        case .details(let session): "details/\(session.sessionId)"
        case .fork(let session): "fork/\(session.sessionId)"
        }
    }
}
