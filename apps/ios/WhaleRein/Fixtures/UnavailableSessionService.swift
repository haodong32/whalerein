// Service used when the live binding cannot initialize. It keeps the app
// running and reports a clear localized failure instead of crashing.
//
// The integration agent selects LiveSessionService; this type remains the
// explicit startup-failure state.

import Foundation
import WhaleReinMobile

@MainActor
final class UnavailableSessionService: SessionService {
    let instanceId: String
    let coreRevision = "unavailable"
    let appVersion: String = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "0.1.0"

    private let code: AppErrorCode

    init(code: AppErrorCode = .integrationUnavailable, instanceId: String = "unavailable") {
        self.code = code
        self.instanceId = instanceId
    }


    private func fail() throws -> Never {
        throw SessionServiceError(code)
    }

    func pairingStart(invitation: String) async throws -> PairingPrompt { try fail() }
    func pairingDecide(approved: Bool, expectedFingerprint: String?) async throws { try fail() }
    func pairingCancel() async {}
    func saveDraft(hostId: String, sessionId: String, text: String) async throws { try fail() }
    func loadDraft(hostId: String, sessionId: String) async throws -> String? { try fail() }
    func clearDraft(hostId: String, sessionId: String) async throws { try fail() }
    func diagnosticsCapture(refresh: Bool) async throws -> DiagnosticsCapture { try fail() }
    func clearDiagnostics() async throws { try fail() }
    func forgetDevice() async throws { try fail() }
    func revoke() async throws { try fail() }
}

/// The stub is also the inventory fallback: a caller that needs Host or
/// session rows must receive the same typed startup failure (for example
/// `keychainUnavailable`) instead of a generic integration error.
extension UnavailableSessionService: SessionInventoryFallback {
    func hosts() async throws -> [HostSummary] { try fail() }

    func sessions(hostId: String) async throws -> [SessionSummary] { try fail() }

    func cachedSessions(hostId: String) async throws -> [SessionSummary] { try fail() }
}
