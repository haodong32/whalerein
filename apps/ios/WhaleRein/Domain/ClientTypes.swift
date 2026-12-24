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

/// One immutable diagnostics capture: the exact document Core shares plus the
/// structured summary Core projected from the same captured facts. The shell
/// renders the summary directly and never parses `text`.
struct DiagnosticsCapture: Hashable, Sendable {
    let text: String
    let bytes: Data
    let localHostRefs: [String: String]
    let appVersion: String
    let summary: DiagnosticsSummaryView
}

struct DiagnosticsLocalHost: Equatable, Sendable {
    let label: String
    let displayName: String
    let osFamily: String?
}

/// A shell-raised failure that still carries Core's generated error code.
///
/// Runtime surfaces dispatch `AppAction`s and Core reports failures as its
/// generated `ErrorCode`; this wrapper lets the shell raise the same error
/// vocabulary for its own guards (no open conversation, missing projection)
/// without a second enum or mapping table.
struct ShellError: Error, Equatable, LocalizedError, Sendable {
    let code: ErrorCode
    let detail: String?

    init(_ code: ErrorCode, detail: String? = nil) {
        self.code = code
        self.detail = detail
    }

    var errorDescription: String? { code.errorKey.string }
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

extension ErrorCode {
    /// Developer-facing token for structured logs. Never shown to the user.
    var logToken: String { String(describing: self) }
}

extension Error {
    /// Core's generated code for a shell-visible failure. Shell guards raise
    /// `ShellError` and bridge dispatch raises `FfiError`; both carry the same
    /// generated vocabulary.
    var coreErrorCode: ErrorCode {
        if let shell = self as? ShellError { return shell.code }
        if let binding = self as? FfiError { return binding.code }
        if let bootstrap = self as? BootstrapError { return bootstrap.coreCode }
        return .internal
    }
}
