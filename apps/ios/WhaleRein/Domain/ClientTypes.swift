// Lightweight client value types and UniFFI extensions for the thin SwiftUI shell.

import Foundation
import WhaleReinMobile

typealias SessionSummary = SessionRow
typealias SessionContext = SessionRef

enum AppScenePhase: Equatable, Sendable {
    case active
    case inactive
    case background
}

struct PairingPrompt: Identifiable, Hashable, Sendable {
    var id: String { hostId }
    let hostId: String
    let accessURL: URL
    let fingerprint: String
    let fingerprintDisplay: String
    let displayName: String
    let osFamily: String
    let expiresAt: Date
}

struct Invitation: Hashable, Sendable {
    let accessURL: URL
    let token: String
    let hostHint: String?
    let expiresAt: Date?
}

enum InvitationParseError: Error, Equatable, Sendable {
    case empty
    case malformed
    case unsupportedScheme
    case invalidAccessURL
    case missingToken
    case expired
}

struct DiagnosticsCapture: Hashable, Sendable {
    let text: String
    let bytes: Data
    let localHostRefs: [String: String]
    let redactionFields: [String]
    let appVersion: String
    let coreVersion: String
}

struct DiagnosticsLocalHost: Equatable, Sendable {
    let label: String
    let displayName: String
    let osFamily: String?
}

enum AppErrorCode: String, CaseIterable, Codable, Sendable {
    case invalidInvitation
    case invitationExpired
    case pairingDeclined
    /// A Cloud Host-pairing authorization expired (409 `authorization_expired`
    /// from `/hosts/{id}/pairing`). Core keeps the Cloud account signed in for
    /// this refusal, so it is a recoverable connect failure rather than the
    /// session loss `.security` describes.
    case authorizationExpired
    case fingerprintMismatch
    case notPaired
    case revoked
    case hostOffline
    case quotaExhausted
    case deviceQuotaExceeded
    case removalReviewRequired
    case unavailable
    case conflict
    case timeout
    case cancelled
    case security
    case internalError
    case unsupportedDelivery
    case staleApproval
    case draftUnavailable
    case integrationUnavailable
    case protocolVersionIncompatible
    case unsupportedCapability
    case keychainUnavailable
    case configuration
    case staleHistory
    case invalidInput
    /// No conversation is open for the requested action.
    case notOpen
    /// The self-hosted server certificate could not be verified. The shell
    /// offers the self-signed CA drawer and a retry.
    case tlsUntrusted
    /// iOS local-network permission (or reachability) refused a LAN server.
    case localNetworkDenied
    /// The invitation names a different self-hosted server than the bound one.
    case serverMismatch
    /// A bound HTTPS server was re-submitted as plaintext HTTP.
    case insecureDowngrade
}

struct SessionServiceError: Error, Equatable, LocalizedError, Sendable {
    let code: AppErrorCode
    let detail: String?

    init(_ code: AppErrorCode, detail: String? = nil) {
        self.code = code
        self.detail = detail
    }

    var errorDescription: String? { L10nKey.errorKey(for: code).string }
}

// MARK: - UniFFI display extensions

extension HostRow: @retroactive Identifiable {
    public var id: String { hostId }
}
extension AppSessionAgent: @retroactive Identifiable {
    public var id: String { agentId }
}
extension TimelineItem: @retroactive Identifiable {
    public var id: String { itemId }
}
extension TimelineBlock: @retroactive Identifiable {
    public var id: String { blockId }
}
extension ApprovalItem: @retroactive Identifiable {
    public var id: String { approvalId }
}
extension AppQuestionBatchView: @retroactive Identifiable {
    public var id: String { batchId }
}
extension AppQuestionItemView: @retroactive Identifiable {}
extension AppQuestionOptionView: @retroactive Identifiable {
    public var id: String { label }
}
extension QueueItemView: @retroactive Identifiable {
    public var id: String { itemId }
}

extension SessionRow: @retroactive Identifiable {
    public var id: String { sessionId }
    var updatedAt: Date { Date(timeIntervalSince1970: Double(updatedAtUnixMs) / 1000) }
    var agentId: String? { instanceId.isEmpty ? nil : instanceId }
}

extension WorkspaceSummaryView: @retroactive Identifiable {
    public var id: String { "\(instanceId)/\(cwd)" }
}

extension SessionListAgentSummary: @retroactive Identifiable {
    public var id: String { agentId }
}

extension ModelPickerGroupView: @retroactive Identifiable {}

extension ModelPickerModelView: @retroactive Identifiable {
    public var id: String { "\(provider)/\(model)" }
}

extension AppSessionDetail {
    var createdAt: Date { Date(timeIntervalSince1970: Double(createdAtUnixMs) / 1000) }
    var updatedAt: Date { Date(timeIntervalSince1970: Double(updatedAtUnixMs) / 1000) }
}

extension AppModelProviderView: @retroactive Identifiable {}
extension AppModelEntryView: @retroactive Identifiable {}
extension AppModelEffortView: @retroactive Identifiable {}
extension AppModelProviderFailureView: @retroactive Identifiable {}

extension FfiError {
    var code: ErrorCode {
        switch self {
        case let .App(error): return error.code
        }
    }
}

extension Error {
    var appErrorCode: AppErrorCode {
        if let service = self as? SessionServiceError { return service.code }
        if let binding = self as? FfiError {
            return AppStateBridge.appErrorCode(binding.code)
        }
        return .internalError
    }
}
