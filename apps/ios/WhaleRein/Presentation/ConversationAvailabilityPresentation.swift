// Single exhaustive presentation projection over `ConversationAvailability`
// and terminal `ErrorCode`. Replaces duplicated per-view switches so
// `.sessionDeleted` and `.reconnecting` stay consistent across the canvas,
// composer banner, input row, and attach menu.

import Foundation
import WhaleReinMobile

struct ConversationAvailabilityPresentation: Equatable {
    let isConfirmedOffline: Bool
    let isTerminalUnavailable: Bool
    let isHostOnlineForPicker: Bool
    let offlineLabel: String

    static func project(
        availability: ConversationAvailability?,
        agentName: String?,
        error: AppError?
    ) -> ConversationAvailabilityPresentation {
        guard let availability else {
            return ConversationAvailabilityPresentation(
                isConfirmedOffline: false,
                isTerminalUnavailable: false,
                isHostOnlineForPicker: false,
                offlineLabel: L10nKey.conversationConnectionOffline.string
            )
        }
        switch availability {
        case .live:
            return ConversationAvailabilityPresentation(
                isConfirmedOffline: false,
                isTerminalUnavailable: false,
                isHostOnlineForPicker: true,
                offlineLabel: L10nKey.conversationConnectionOffline.string
            )
        case .reconnecting:
            // Transient reconnect stays a passive readout in the navigation
            // subtitle rather than a composer offline banner, while keeping
            // Host-backed file picking marked offline until reattached.
            return ConversationAvailabilityPresentation(
                isConfirmedOffline: false,
                isTerminalUnavailable: false,
                isHostOnlineForPicker: false,
                offlineLabel: L10nKey.conversationConnectionOffline.string
            )
        case .hostOffline:
            return ConversationAvailabilityPresentation(
                isConfirmedOffline: true,
                isTerminalUnavailable: false,
                isHostOnlineForPicker: false,
                offlineLabel: L10nKey.conversationOfflineHost.string
            )
        case .agentOffline:
            let trimmed = agentName?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let label = trimmed.isEmpty
                ? L10nKey.conversationOfflineAgent.string
                : "\(trimmed) \(L10nKey.sessionsAgentOffline.string)"
            return ConversationAvailabilityPresentation(
                isConfirmedOffline: true,
                isTerminalUnavailable: false,
                isHostOnlineForPicker: false,
                offlineLabel: label
            )
        case .sessionDeleted:
            return ConversationAvailabilityPresentation(
                isConfirmedOffline: true,
                isTerminalUnavailable: true,
                isHostOnlineForPicker: false,
                offlineLabel: error?.code.errorKey.string ?? L10nKey.conversationConnectionTerminal.string
            )
        case .unavailable:
            return ConversationAvailabilityPresentation(
                isConfirmedOffline: true,
                isTerminalUnavailable: true,
                isHostOnlineForPicker: false,
                offlineLabel: error?.code.errorKey.string ?? L10nKey.conversationConnectionTerminal.string
            )
        }
    }

    static func errorSymbol(for code: ErrorCode) -> String {
        switch code {
        case .hostOffline, .timeout, .channelMismatch:
            return "wifi.slash"
        case .unauthorized, .authenticationRequired, .authorizationExpired, .revoked:
            return "lock.slash"
        case .notFound:
            return "doc.questionmark"
        default:
            return "exclamationmark.triangle"
        }
    }
}
