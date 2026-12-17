// Session-scoped management actions opened from the conversation title or list:
// details carry identifiers, and Fork is a direct flow into the forked child.

import SwiftUI
import WhaleReinMobile

extension RootView {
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

    // MARK: - Fork

    /// Fork from the conversation title menu or a session list row. Core inserts
    /// the child into the session list; the shell only navigates into that row.
    func startFork(hostId: String, sessionId: String) {
        guard forkingSessionId == nil else { return }
        forkingSessionId = "\(hostId)/\(sessionId)"
        Task { await runFork(hostId: hostId, sessionId: sessionId) }
    }

    func runFork(hostId: String, sessionId: String) async {
        guard let bridge = app.bridge else {
            forkingSessionId = nil
            return
        }
        await bridge.forkSession(hostId: hostId, sessionId: sessionId)
        bridge.refresh(.sessionManagement)
        bridge.refresh(.sessionList)
        if forkingSessionId == "\(hostId)/\(sessionId)" {
            forkingSessionId = nil
        }

        let fork = forkReceipt(bridge: bridge, hostId: hostId, sessionId: sessionId)
        switch fork?.status {
        case .confirmed:
            guard let childId = fork?.childSessionId, !childId.isEmpty else {
                forkFailure = ForkFailure(
                    hostId: hostId,
                    sessionId: sessionId,
                    message: L10nKey.sessionsReceiptLookup.string
                )
                return
            }
            if let child = childRow(bridge: bridge, hostId: hostId, sessionId: childId) {
                app.openConversation(hostId: hostId, session: child)
                return
            }
            // The receipt confirmed the child before Core's row reached this
            // snapshot; refresh once, then navigate or report.
            await app.refreshSwitcher()
            if let child = childRow(bridge: bridge, hostId: hostId, sessionId: childId) {
                app.openConversation(hostId: hostId, session: child)
            } else {
                forkFailure = ForkFailure(
                    hostId: hostId,
                    sessionId: sessionId,
                    message: L10nKey.sessionsReceiptLookup.string
                )
            }
        case .uncertain:
            forkFailure = ForkFailure(
                hostId: hostId,
                sessionId: sessionId,
                message: L10nKey.sessionsReceiptUncertain.string
            )
        case .failed:
            let message = fork?.error.map {
                L10nKey.errorKey(for: AppStateBridge.appErrorCode($0.code)).string
            } ?? L10nKey.errorInternal.string
            forkFailure = ForkFailure(hostId: hostId, sessionId: sessionId, message: message)
        case .idle, .submitting, .none:
            let message = bridge.lastErrorCode.map {
                L10nKey.errorKey(for: AppStateBridge.appErrorCode($0)).string
            } ?? L10nKey.errorInternal.string
            forkFailure = ForkFailure(
                hostId: hostId,
                sessionId: sessionId,
                message: message
            )
        }
    }

    private func forkReceipt(
        bridge: AppStateBridge,
        hostId: String,
        sessionId: String
    ) -> ForkSessionView? {
        guard let management = bridge.sessionManagement,
              management.session?.hostId == hostId,
              management.session?.sessionId == sessionId
        else { return nil }
        return management.fork
    }

    private func childRow(
        bridge: AppStateBridge,
        hostId: String,
        sessionId: String
    ) -> SessionRow? {
        bridge.sessionRows.first { $0.hostId == hostId && $0.sessionId == sessionId }
    }
}

enum ConversationManagement: Identifiable {
    case details(hostId: String, sessionId: String)

    var id: String {
        switch self {
        case .details(let hostId, let sessionId): "details/\(hostId)/\(sessionId)"
        }
    }
}

/// One failed or uncertain fork awaiting Retry / Refresh.
struct ForkFailure: Identifiable {
    let id = UUID()
    let hostId: String
    let sessionId: String
    let message: String
}

// MARK: - Root chrome helpers

extension RootView {
    var currentScopedId: String? {
        guard let active = app.conversation else { return nil }
        return "\(active.hostId)/\(active.sessionId)"
    }

    var developerStatusHidden: Bool {
        #if DEBUG
        runtime.hidesDeveloperStatus
        #else
        false
        #endif
    }

    var forkProgressBanner: some View {
        HStack(spacing: 8) {
            ProgressView()
                .controlSize(.small)
            Text(L10nKey.conversationForkInProgress.key)
                .font(.footnote.weight(.medium))
                .foregroundStyle(.primary)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .background(.regularMaterial, in: Capsule())
        .overlay(
            Capsule().strokeBorder(Color(.separator).opacity(0.4), lineWidth: 0.5)
        )
        .padding(.top, 8)
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("conversation.fork.progress")
    }
}
