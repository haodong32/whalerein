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
    static func errorKey(for code: ErrorCode, surface: ErrorSurface = .host) -> L10nKey {
        code.errorKey(surface: surface)
    }

    /// One exhaustive presentation mapping for Core's typed pairing failure.
    ///
    /// This is the only place the shell turns a pairing outcome into copy; no
    /// business decision is made here. Attempt-level failures that need an
    /// action (TLS trust, local network) are derived from the retained legacy
    /// `code` in `StandalonePairingOutcomeMapping.presentationCode(for:)`.
    static func pairingFailureKey(for failure: PairingFailure) -> L10nKey {
        switch failure {
        case .empty:
            return .invitationEmpty
        case .malformed:
            return .invitationMalformed
        case .unsupportedScheme:
            return .invitationUnsupportedScheme
        case .missingToken:
            return .invitationMissingToken
        case .invalidAccessUrl:
            return .invitationInvalidAccessURL
        case .expired:
            return .invitationExpired
        case .timeout:
            return .errorTimeout
        case .cancelled:
            return .errorCancelled
        case .fingerprintMismatch:
            return .pairingFailed
        case .invalidInput:
            return .errorInvalidInput
        case .hostOffline:
            return .errorHostOffline
        case .revoked:
            return .errorRevoked
        case .protocolVersionIncompatible:
            return .errorProtocolIncompatible
        case .conflict:
            return .errorConflict
        case .unavailable:
            return .errorUnavailable
        case .notPaired:
            return .errorNotPaired
        case .internal:
            return .errorInternal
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

extension ErrorCode {
    /// The one shell error → copy mapping, exhaustive over Core's generated
    /// error vocabulary. A new Core variant fails compilation here instead of
    /// silently rendering the wrong message.
    func errorKey(surface: L10nKey.ErrorSurface = .host) -> L10nKey {
        switch (surface, self) {
        case (.cloudSignIn, .revoked):
            return .cloudSessionEnded
        case (.cloudSignIn, .unauthorized), (.cloudSignIn, .authenticationRequired),
             (.cloudSignIn, .invalidInput), (.cloudSignIn, .selectionRequired),
             (.cloudSignIn, .payloadTooLarge), (.cloudSignIn, .unknownScenario):
            return .cloudSignInFailed
        case (.cloudSignIn, .hostOffline), (.cloudSignIn, .timeout):
            return .cloudUnavailable
        case (.cloudService, .revoked), (.cloudService, .unauthorized),
             (.cloudService, .authenticationRequired):
            return .cloudSessionEnded
        case (.cloudService, .hostOffline), (.cloudService, .timeout),
             (.cloudService, .unavailable):
            return .cloudUnavailable
        default:
            break
        }
        switch self {
        case .invalidInput, .selectionRequired, .payloadTooLarge, .unknownScenario:
            return .errorInvalidInput
        case .notFound, .instanceUnavailable, .unavailable:
            return .errorUnavailable
        case .unauthorized, .authenticationRequired:
            return .errorSecurity
        case .authorizationExpired:
            return .errorAuthorizationExpired
        case .revoked:
            return .errorRevoked
        case .quotaExhausted, .rateLimited:
            return .errorQuotaExhausted
        case .deviceQuotaExceeded:
            return .errorDeviceQuotaExceeded
        case .removalReviewRequired:
            return .cloudHostRemoveReview
        case .hostOffline, .channelMismatch:
            return .errorHostOffline
        case .hostRejected, .internal, .other:
            return .errorInternal
        case .timeout, .unknownResult:
            return .errorTimeout
        case .conflict, .staleCatalog, .approvalDigestMismatch:
            return .errorConflict
        case .unsupported:
            return .errorUnsupportedCapability
        case .protocolIncompatible:
            return .errorProtocolIncompatible
        case .cancelled:
            return .errorCancelled
        case .notPaired:
            return .errorNotPaired
        case .notOpen:
            return .errorNotOpen
        case .tlsUntrusted:
            return .errorTlsUntrusted
        case .localNetworkDenied:
            return .errorLocalNetworkDenied
        case .serverMismatch:
            return .errorServerMismatch
        case .invitationExpired:
            return .pairingExpired
        case .invitationInvalid:
            return .pairingFailed
        case .insecureDowngrade:
            return .errorInsecureDowngrade
        }
    }

    var errorKey: L10nKey { errorKey(surface: .host) }
}

extension PairingFailure {
    /// Presentation classification for the conversation chrome and pairing
    /// action cards. The typed `PairingFailure` stays the source of truth; the
    /// generated code is only the shared error vocabulary it maps onto.
    var coreCode: ErrorCode {
        switch self {
        case .empty, .malformed, .unsupportedScheme, .invalidAccessUrl, .missingToken,
             .invalidInput:
            return .invalidInput
        case .expired:
            return .invitationExpired
        case .timeout:
            return .timeout
        case .cancelled:
            return .cancelled
        case .fingerprintMismatch:
            return .conflict
        case .hostOffline:
            return .hostOffline
        case .revoked:
            return .revoked
        case .protocolVersionIncompatible:
            return .protocolIncompatible
        case .conflict:
            return .conflict
        case .unavailable:
            return .unavailable
        case .notPaired:
            return .notPaired
        case .internal:
            return .internal
        }
    }
}
