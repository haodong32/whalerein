// Presentation mapping from Core's pairing projection to shell copy.
//
// The flow model owns the shell state; this helper owns the pure mappings the
// flow applies to a projected outcome: the presentation error code, and whether
// a failed preflight must still be submitted to Core. Kept beside the flow
// types so the model file stays inside its budget.

import WhaleReinMobile

enum StandalonePairingOutcomeMapping {
    /// Map the projection's typed failure to the presentation error code.
    ///
    /// Two actionable codes survive only in the retained legacy `code` because
    /// the typed enum folds both into `unavailable`: a TLS trust failure (offer
    /// the CA drawer) and a denied local-network path (offer the LAN hint).
    static func presentationCode(for outcome: AppPairingOutcome) -> ErrorCode {
        switch outcome.code {
        case "tls_untrusted": return .tlsUntrusted
        case "local_network_denied": return .localNetworkDenied
        default: break
        }
        guard let failure = outcome.failure else { return .internal }
        return failure.coreCode
    }

    /// Invitation-grammar failures are inline input feedback, not operational
    /// attempt failures that keep a retry card on the scanner.
    static func isInvitationValidationFailure(_ code: ErrorCode) -> Bool {
        switch code {
        case .invalidInput, .invitationInvalid, .invitationExpired, .insecureDowngrade:
            return true
        default:
            return false
        }
    }

    /// A preflight failure that Core would report again as the attempt's typed
    /// outcome must not stop the submission: the grammar belongs to Core, and
    /// access failures (revoked, incompatible protocol, TLS trust) are only
    /// observable through the pairing projection the reconciliation translates.
    static func shouldSubmitDespitePreflightFailure(_ code: ErrorCode) -> Bool {
        if isInvitationValidationFailure(code) { return true }
        switch code {
        case .revoked, .protocolIncompatible, .tlsUntrusted:
            return true
        default:
            return false
        }
    }
}
