// The Swift adapter boundary that the future Rust UniFFI binding implements as
// LiveSessionService. Presentation code only depends on this protocol, so
// fixtures can be replaced without touching screens or models.

import Foundation
import WhaleReinMobile

@MainActor
protocol SessionService: AnyObject {
    /// Stable app configuration instance this service was opened for.
    var instanceId: String { get }
    var coreRevision: String { get }
    var appVersion: String { get }
    // Pairing
    func pairingStart(invitation: String) async throws -> PairingPrompt
    func pairingDecide(approved: Bool, expectedFingerprint: String?) async throws
    func pairingCancel() async

    // Hosts and sessions
    func sessionAgents(hostId: String) async throws -> [SessionAgentChoice]

    // Drafts
    func saveDraft(hostId: String, sessionId: String, text: String) async throws
    func loadDraft(hostId: String, sessionId: String) async throws -> String?
    func clearDraft(hostId: String, sessionId: String) async throws

    // Diagnostics
    /// One capture of Core's immutable redacted diagnostic document.
    ///
    /// `refresh == false` returns the current capture (building it on the first
    /// call); `refresh == true` replaces it with a new explicit capture. Reads
    /// local Core state only: it never writes a file, uploads anything or opens
    /// a channel.
    func diagnosticsCapture(refresh: Bool) async throws -> DiagnosticsCapture
    /// Local-only decoration for the capture's anonymous Host labels. See the
    /// default implementation for the privacy contract.
    func diagnosticsLocalHosts(for capture: DiagnosticsCapture) async -> [DiagnosticsLocalHost]
    /// Clears Core's bounded diagnostic journal for this instance.
    func clearDiagnostics() async throws

    // Device lifecycle
    func forgetDevice() async throws
    func revoke() async throws
}


extension SessionService {
    func sessionAgents(hostId: String) async throws -> [SessionAgentChoice] { [] }

    /// Local-only decoration for the capture's anonymous Host labels.
    ///
    /// An implementation resolves the selected profile's currently authorized
    /// directory entries and its verified Host binding. It returns only labels
    /// it can associate unambiguously; the default returns nothing so every row
    /// stays anonymous. Directory names, OS families and join keys must never
    /// be written into the capture document, logs or telemetry.
    func diagnosticsLocalHosts(for capture: DiagnosticsCapture) async -> [DiagnosticsLocalHost] { [] }
}

/// Read-only Host/session inventory for a service that has no shared controller
/// (the explicit startup-failure stub and unit-test doubles).
///
/// Production services always expose `AppStateProviding`; models prefer the
/// bridge and only reach this fallback when no controller exists.
@MainActor
protocol SessionInventoryFallback: AnyObject {
    func hosts() async throws -> [HostSummary]
    func sessions(hostId: String) async throws -> [SessionSummary]
    func cachedSessions(hostId: String) async throws -> [SessionSummary]
}
