// Passive navigation subtitle resolution and syncing anti-flicker grace for
// ``ConversationView``. Kept as pure presentation formatting over Core's
// ``SessionConnectionPresentation`` so the view file stays small and testable.

import Foundation
import WhaleReinMobile

enum ConversationSubtitlePresentation {
    /// Brief grace before surfacing "Syncing" when dropping straight from a
    /// healthy state (e.g. short background return over a retained WebSocket),
    /// so sub-400ms syncs do not flash the subtitle.
    static let syncingGrace: Duration = .milliseconds(400)

    static func shouldDeferSyncing(
        from current: SessionConnectionPresentation?,
        to next: SessionConnectionPresentation
    ) -> Bool {
        guard case .syncing = next else { return false }
        switch current {
        case .healthy, .degraded:
            return true
        default:
            return false
        }
    }

    /// Resolve the presentation shown on the current render frame. Deferring
    /// synchronously when `shouldDeferSyncing` holds avoids a 1-frame flash of
    /// "Syncing" before `.task(id:)` arms `gracePending`.
    static func displayedPresentation(
        current: SessionConnectionPresentation?,
        incoming: SessionConnectionPresentation,
        gracePending: Bool
    ) -> SessionConnectionPresentation {
        if gracePending || shouldDeferSyncing(from: current, to: incoming) {
            return current ?? incoming
        }
        return incoming
    }

    static func steadySubtitle(agentName: String?, hostDisplayName: String?) -> String? {
        if let name = agentName?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
            return name
        }
        if let host = hostDisplayName?.trimmingCharacters(in: .whitespacesAndNewlines), !host.isEmpty {
            return host
        }
        return nil
    }

    static func text(
        presentation: SessionConnectionPresentation,
        agentName: String?,
        hostDisplayName: String?
    ) -> String? {
        switch presentation {
        case .healthy, .degraded:
            // Keep a steady two-line header on both single-Agent and multi-Agent
            // Hosts so transient Syncing/Reconnecting states swap subtitle text
            // in place without vertically shifting the navigation title.
            return steadySubtitle(agentName: agentName, hostDisplayName: hostDisplayName)
        case .syncing:
            return L10n.conversationConnectionSyncing.string
        case .connecting:
            return L10nKey.conversationConnectionConnecting.string
        case .reconnecting:
            return L10nKey.conversationConnectionReconnecting.string
        case .hostOffline:
            return L10nKey.conversationOfflineHost.string
        case .agentOffline(let name):
            if let name, !name.isEmpty {
                return "\(name) \(L10n.sessionsAgentOffline.string)"
            }
            return L10n.conversationOfflineAgent.string
        case .terminal(let code):
            if code == "session_deleted" {
                return L10nKey.conversationConnectionTerminal.string
            }
            return L10nKey.hostConnectionErrorKey(for: code).string
        }
    }
}
