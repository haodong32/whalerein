// Localized selection for errors and status values. This is the single place
// presentation models ask for a key, which keeps status/error text out of views
// and makes both languages testable without UI automation.

import Foundation
import WhaleReinMobile

extension L10nKey {
    enum ErrorSurface {
        case host
        case cloudSignIn
        case cloudService
    }

    /// Single localized error-key resolver parameterized by UI surface.
    /// Cloud sign-in and Cloud service surfaces avoid Host/Standalone wording
    /// for session loss and reachability; all other codes share the base map.
    static func errorKey(for code: AppErrorCode, surface: ErrorSurface = .host) -> L10nKey {
        switch (surface, code) {
        case (.cloudSignIn, .revoked):
            return .cloudSessionEnded
        case (.cloudSignIn, .security), (.cloudSignIn, .invalidInput):
            return .cloudSignInFailed
        case (.cloudSignIn, .hostOffline), (.cloudSignIn, .timeout):
            return .cloudUnavailable
        case (.cloudService, .revoked), (.cloudService, .security):
            return .cloudSessionEnded
        case (.cloudService, .hostOffline), (.cloudService, .timeout), (.cloudService, .unavailable):
            return .cloudUnavailable
        default:
            break
        }
        switch code {
        case .invalidInvitation, .pairingDeclined, .fingerprintMismatch:
            return .pairingFailed
        case .invitationExpired:
            return .pairingExpired
        case .notPaired:
            return .errorNotPaired
        case .revoked:
            return .errorRevoked
        case .authorizationExpired:
            return .errorAuthorizationExpired
        case .hostOffline:
            return .errorHostOffline
        case .quotaExhausted:
            return .errorQuotaExhausted
        case .deviceQuotaExceeded:
            return .errorDeviceQuotaExceeded
        case .removalReviewRequired:
            return .cloudHostRemoveReview
        case .unavailable:
            return .errorUnavailable
        case .conflict, .staleApproval:
            return .errorConflict
        case .timeout:
            return .errorTimeout
        case .cancelled:
            return .errorCancelled
        case .security:
            return .errorSecurity
        case .internalError:
            return .errorInternal
        case .unsupportedDelivery:
            return .conversationDeliveryUnsupported
        case .draftUnavailable:
            return .errorDraftUnavailable
        case .integrationUnavailable:
            return .errorIntegrationUnavailable
        case .protocolVersionIncompatible:
            return .errorProtocolIncompatible
        case .unsupportedCapability:
            return .errorUnsupportedCapability
        case .keychainUnavailable:
            return .errorKeychainUnavailable
        case .configuration:
            return .errorConfiguration
        case .staleHistory:
            return .errorStaleHistory
        case .invalidInput:
            return .errorInvalidInput
        case .notOpen:
            return .errorNotOpen
        case .tlsUntrusted:
            return .errorTlsUntrusted
        case .localNetworkDenied:
            return .errorLocalNetworkDenied
        case .serverMismatch:
            return .errorServerMismatch
        case .insecureDowngrade:
            return .errorInsecureDowngrade
        }
    }

    static func invitationErrorKey(for error: InvitationParseError) -> L10nKey {
        switch error {
        case .empty:
            return .invitationEmpty
        case .malformed:
            return .invitationMalformed
        case .unsupportedScheme:
            return .invitationUnsupportedScheme
        case .missingToken:
            return .invitationMissingToken
        case .invalidAccessURL:
            return .invitationInvalidAccessURL
        case .expired:
            return .invitationExpired
        }
    }

    /// Conversation chrome label for the authoritative Host connection.
    /// `unknown` is "connecting" because the monitor is about to open it; it
    /// must never be shown as offline just because no state arrived yet.
    static func connectionKey(for status: HostConnectionStatus) -> L10nKey {
        switch status {
        case .unknown, .connecting:
            return .conversationConnectionConnecting
        case .connected:
            return .conversationConnectionOnline
        case .degraded:
            return .conversationConnectionDegraded
        case .reconnecting:
            return .conversationConnectionReconnecting
        case .disconnected, .offline:
            return .conversationConnectionOffline
        case .unavailable(let code):
            return hostConnectionErrorKey(for: code)
        }
    }

    /// Host list row label. Rows keep the shorter presence wording while they
    /// derive from the same Host status; terminal failures keep the actionable
    /// error instead of collapsing to "offline".
    /// Actionable text for a terminal Host connection failure.
    static func hostConnectionErrorKey(for code: String) -> L10nKey {
        switch code.lowercased() {
        case "revoked":
            return .errorRevoked
        case "unauthorized", "authority_closed", "forbidden":
            // 4403 closes the authority after session/device revocation; the
            // Host-connection code keeps the raw wire/session reason while the
            // user-facing action is the same re-pair flow as unauthorized.
            return .errorUnauthorized
        case "not_paired":
            return .errorNotPaired
        case "quota_exhausted":
            return .errorQuotaExhausted
        case "protocol_version_incompatible":
            return .errorProtocolIncompatible
        default:
            return .errorUnavailable
        }
    }

    /// English distinguishes one from many. Simplified Chinese uses the same
    /// wording in both catalogs; selecting by count keeps the caller explicit
    /// and testable instead of embedding grammar in a view.
    static func messageCountKey(for count: Int) -> L10nKey {
        count == 1 ? .conversationMessageCount : .conversationMessageCountPlural
    }

    static func unreadCountKey(for count: Int) -> L10nKey {
        count == 1 ? .conversationUnreadCount : .conversationUnreadCountPlural
    }
}
