// Domain types mirroring the Swift/Rust binding contract for the iOS client.
// Keep this file free of UI imports: presentation models and fixtures depend on
// it, and the future LiveSessionService maps UniFFI records into these types.

import Foundation
import WhaleReinMobile

// MARK: - Host connection

/// One authoritative connection snapshot for a Host. `nil` from
/// `SessionService.hostConnection(hostId:)` means the connection was never
/// opened, which is distinct from an `offline` snapshot.
struct HostConnectionSnapshot: Equatable, Hashable, Sendable {
    let hostId: String
    /// Core's connection state name, e.g. `connected`, `connecting`, `offline`.
    let state: String
    /// Terminal failure code, present only for terminal failures.
    let code: String?
    let sinceUnixMs: UInt64
}

// MARK: - Hosts and pairing

struct HostSummary: Identifiable, Hashable, Codable, Sendable {
    let hostId: String
    let online: Bool
    let fingerprint: String
    let protocolVersion: String
    var displayName: String? = nil
    var agentCount: UInt32? = nil
    var connectedClients: UInt32? = nil
    var summaryObservedAtUnixMs: Int64? = nil
    var summaryStale: Bool? = nil
    /// Authoritative connection state from the shared shell, when observed.
    var connectionState: String? = nil

    var id: String { hostId }
}

struct PairingPrompt: Identifiable, Hashable, Sendable {
    let hostId: String
    let accessURL: URL
    let fingerprint: String
    let fingerprintDisplay: String
    /// Advisory pre-pair directory preview; empty when Access did not answer.
    let displayName: String
    let osFamily: String
    /// Presentation addition: the confirmation window the user can act within.
    let expiresAt: Date

    var id: String { "\(hostId)/\(fingerprint)" }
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
    case missingToken
    case invalidAccessURL
    case expired
}

// MARK: - Sessions

typealias SessionSummary = SessionRow

extension SessionRow: Identifiable {
    public var id: String { sessionId }

    /// Stable Host-owned Agent ID mirrored from the source instance id.
    var agentId: String? { instanceId.isEmpty ? nil : instanceId }

    var updatedAt: Date { Date(timeIntervalSince1970: Double(updatedAtUnixMs) / 1000) }

    /// Convenience construction for view-only rows; authoritative rows always
    /// come from `SessionListSnapshot`.
    init(
        sessionId: String,
        title: String,
        updatedAtUnixMs: Int64,
        cwd: String,
        running: Bool = false,
        archived: Bool = false,
        agentId: String? = nil
    ) {
        self.init(
            hostId: "",
            sessionId: sessionId,
            title: title,
            cwd: cwd,
            createdAtUnixMs: updatedAtUnixMs,
            updatedAtUnixMs: updatedAtUnixMs,
            running: running,
            agentAvailable: true,
            blank: false,
            archived: archived,
            queuedPrompts: 0,
            instanceId: agentId ?? "",
            canFork: false
        )
    }
}

struct SessionCapabilities: Hashable, Sendable {
    var running: Bool
    var supportsSteer: Bool
    var supportsQueue: Bool
    var supportsStartIfIdle: Bool = true
    var supportsSending: Bool { supportsStartIfIdle || supportsQueue || supportsSteer }
    /// True only when the Source reports interrupt support. Stop is additionally
    /// gated by `running`.
    var supportsInterrupt: Bool = false
    /// Per-action queue capabilities. A read-only queue stays visible while a
    /// mutation path is unsupported.
    var supportsQueueRead: Bool = false
    var supportsQueueEdit: Bool = false
    var supportsQueueRemove: Bool = false
    var supportsQueuePromote: Bool = false
    /// Independent bounded committed-history pages.
    var supportsHistoryPage: Bool = true
    /// Exact committed-message reads by reference.
    var supportsHistoryExact: Bool = true
    /// Typed attachment metadata and verified downloads.
    var supportsAttachments: Bool = true
    /// The Source can stream displayable reasoning blocks.
    var supportsReasoning: Bool = true
    /// The Source reports typed tool activities.
    var supportsToolActivity: Bool = true

    static let idle = SessionCapabilities(
        running: false,
        supportsSteer: true,
        supportsQueue: true,
        supportsInterrupt: true,
        supportsQueueRead: true,
        supportsQueueEdit: true,
        supportsQueueRemove: true,
        supportsQueuePromote: true
    )
    static let running = SessionCapabilities(
        running: true,
        supportsSteer: true,
        supportsQueue: true,
        supportsInterrupt: true,
        supportsQueueRead: true,
        supportsQueueEdit: true,
        supportsQueueRemove: true,
        supportsQueuePromote: true
    )
}

typealias SessionContext = SessionRef

// MARK: - Conversation

enum MessageRole: String, Codable, Sendable {
    case user
    case assistant
    case tool
    case notice
    case system
    /// A role this build does not classify; never treated as user content.
    case unknown
}

enum BlockKind: String, Codable, Sendable {
    case text
    case reasoning
    case tool
    case notice
    case attachment
    case question
    /// A block kind this build does not classify.
    case unknown
}

/// One ordered, displayable part of a settled tool result. Attachment parts
/// keep the opaque occurrence reference so the row can request a verified
/// download without flattening the result to text.
enum ToolResultPart: Hashable, Sendable {
    case text(String)
    case attachment(AttachmentBlock)
}

enum ToolState: String, Codable, Sendable {
    case preparing
    case running
    case succeeded
    case failed
    case interrupted
    case abandoned
    case unknown
}

/// Core-normalized tool activity. The call and result occurrences are already
/// merged by Core; the app never correlates them itself.
struct ToolActivity: Hashable, Sendable {
    let callId: String
    let name: String
    let summary: String?
    let state: ToolState
    let stages: [String]
    let progress: String?
    let failureCode: String?
    let result: [ToolResultPart]
    let callMissing: Bool

    /// Display body: settled result text when one exists, then the call summary
    /// or progress. It never invents a state.
    var displayText: String {
        let parts = result.map { part -> String in
            switch part {
            case .text(let text): return text
            case .attachment(let attachment): return attachment.name
            }
        }
        if !parts.isEmpty { return parts.joined(separator: "\n") }
        return summary ?? progress ?? ""
    }
}

/// One canonical committed attachment occurrence. `attachmentRef` is opaque
/// Source evidence, never a path or authorization token.
struct AttachmentBlock: Hashable, Sendable {
    let mediaType: String
    let name: String
    let size: Int64
    let available: Bool
    let attachmentRef: String
}

struct ConversationBlock: Identifiable, Hashable, Sendable {
    let blockId: String
    let kind: BlockKind
    let text: String
    let toolName: String?
    let toolActivity: ToolActivity?
    let attachment: AttachmentBlock?

    var id: String { blockId }

    init(
        blockId: String,
        kind: BlockKind,
        text: String,
        toolName: String? = nil,
        toolActivity: ToolActivity? = nil,
        attachment: AttachmentBlock? = nil
    ) {
        self.blockId = blockId
        self.kind = kind
        self.text = text
        self.toolName = toolName
        self.toolActivity = toolActivity
        self.attachment = attachment
    }
}

struct ConversationMessage: Identifiable, Hashable, Sendable {
    let messageId: String
    let role: MessageRole
    let blocks: [ConversationBlock]
    let createdAtUnixMs: Int64
    var deliveryId: String? = nil

    var id: String { messageId }

    var plainText: String { blocks.map(\.text).joined(separator: "\n") }
}

// MARK: - Committed history

/// Scoped reference to one canonical committed message. Resolve its body with
/// an exact Core read; the reference itself never carries content.
struct MessageReference: Hashable, Sendable {
    let hostId: String
    let sessionId: String
    let messageId: String
    let sourceLocator: String
    let projectionId: String

    var session: SessionContext {
        SessionContext(hostId: hostId, sessionId: sessionId)
    }
}

enum HistorySource: Hashable, Sendable {
    case online
    case cache
}

struct ConversationHistoryPage: Hashable, Sendable {
    let source: HistorySource
    let projection: String
    let complete: Bool
    let messages: [ConversationMessage]
    let activities: [ToolActivity]
    let continuation: String?
}

/// Explicit provenance for a committed-history view.
enum HistoryProvenance: String, Codable, Sendable {
    case online
    case cache
    case unavailable
}

// MARK: - Approvals

/// One pending approval with the exact version and digest the user reviewed.
///
/// The shared controller projects these values; the shell only renders them and
/// dispatches the reviewed identity back to Rust.
struct Approval: Identifiable, Hashable, Sendable {
    let approvalId: String
    let sessionId: String
    let toolName: String
    let callId: String
    let reason: String
    let version: Int64
    let expiresAtUnixMs: Int64
    let digestHex: String
    var state: ApprovalState
    let reviewAction: String
    let reviewTarget: String
    let reviewImpact: String
    let reviewAvailability: String

    var id: String { approvalId }

    var expiresAt: Date { Date(timeIntervalSince1970: Double(expiresAtUnixMs) / 1000) }

    var isActionable: Bool { state == .pending }

    /// Bounded, Host-masked review facts for this exact variant. `nil` means
    /// the Host did not supply a projection, so the card states the limitation.
    var review: ApprovalReviewDetails? {
        if reviewAvailability.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return nil
        }
        let availability = ApprovalReviewAvailability(bindingLabel: reviewAvailability)
        return ApprovalReviewDetails(
            action: reviewAction.isEmpty ? nil : reviewAction,
            target: reviewTarget.isEmpty ? nil : reviewTarget,
            impact: reviewImpact.isEmpty ? nil : reviewImpact,
            availability: availability
        )
    }

    init(
        approvalId: String,
        sessionId: String,
        toolName: String,
        callId: String,
        reason: String,
        version: Int64,
        expiresAtUnixMs: Int64,
        digestHex: String,
        state: ApprovalState,
        review: ApprovalReviewDetails? = nil
    ) {
        self.approvalId = approvalId
        self.sessionId = sessionId
        self.toolName = toolName
        self.callId = callId
        self.reason = reason
        self.version = version
        self.expiresAtUnixMs = expiresAtUnixMs
        self.digestHex = digestHex
        self.state = state
        self.reviewAction = review?.action ?? ""
        self.reviewTarget = review?.target ?? ""
        self.reviewImpact = review?.impact ?? ""
        self.reviewAvailability = review?.availability.rawValue ?? ""
    }
}

enum ApprovalState: String, Hashable, Sendable {
    case pending
    case allowed
    case rejected
    case expired
    case changed
    case unavailable
    case resolvedElsewhere
    case unknown

    /// Terminal states must survive a pending-only refresh. Core's approval
    /// listing returns only pending requests, so replacing the local list with
    /// that result would erase the card the user just decided.
    var isTerminal: Bool { self != .pending }
}

/// One Host-projected review for a protected tool call. The values are already
/// bounded and credential-masked on the Host; the client renders them as facts
/// and never reconstructs or guesses a missing one from the tool name or raw
/// arguments.
struct ApprovalReviewDetails: Hashable, Sendable {
    let action: String?
    let target: String?
    let impact: String?
    let availability: ApprovalReviewAvailability

    /// Every essential fact is present and verified for this variant.
    var isComplete: Bool {
        guard availability == .complete else { return false }
        return !(action ?? "").isEmpty
            && !(target ?? "").isEmpty
            && !(impact ?? "").isEmpty
    }
}

enum ApprovalReviewAvailability: String, Hashable, Sendable {
    /// The Host verified every essential fact for this call.
    case complete
    /// The Host could not safely establish an essential fact.
    case incomplete
    /// The Host released no review details for this device (missing facts or
    /// no current approval right). The card states the limitation and exposes
    /// nothing.
    case unavailable

    init(bindingLabel: String) {
        switch bindingLabel.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "complete": self = .complete
        case "incomplete": self = .incomplete
        case "unavailable", "unauthorized", "forbidden", "revoked": self = .unavailable
        default: self = .unavailable
        }
    }
}

/// Identifies the exact approval variant the user reviewed. A decision is only
/// submitted when both the version and digest still match this value.
struct ApprovalReview: Hashable, Sendable {
    let approvalId: String
    let version: Int64
    let digestHex: String

    init(approval: Approval) {
        approvalId = approval.approvalId
        version = approval.version
        digestHex = approval.digestHex
    }
}

// MARK: - Pending questions

/// Readiness of the question facet. Only `current` establishes that no pending
/// questions exist; every other state is explicitly not an empty collection.
enum QuestionFreshness: Hashable, Sendable {
    case loading
    case current
    case stale
    case unavailable
    case unsupported
}

/// The exact native guard a submission must revalidate. Observation freshness
/// never substitutes for these fields.
struct QuestionGuard: Hashable, Sendable {
    let sessionID: String
    let batchID: String
    let sourceEpoch: String
    let version: UInt64
    let digestHex: String
    let phase: String

    var isAnswerablePhase: Bool {
        phase == "QUESTION_OPEN" || phase == "QUESTION_CONTINUED"
    }
}

struct QuestionOption: Identifiable, Hashable, Sendable {
    let label: String
    let description: String?

    var id: String { label }
}

struct QuestionSubject: Hashable, Sendable {
    let callId: String?
}

struct QuestionIntent: Hashable, Sendable {
    let kind: String
    let approve: String
    let reject: String?
    let always: String?
    let callId: String?
    let subject: QuestionSubject?
    let displayQuestion: [String: String]?
    let displayDetail: [String: String]?
    let displayApprove: [String: String]?

    var callID: String? { callId }

    init(
        kind: String,
        approve: String,
        reject: String?,
        always: String?,
        callID: String?,
        subject: QuestionSubject?,
        displayQuestion: [String: String]?,
        displayDetail: [String: String]?,
        displayApprove: [String: String]?
    ) {
        self.kind = kind
        self.approve = approve
        self.reject = reject
        self.always = always
        self.callId = callID
        self.subject = subject
        self.displayQuestion = displayQuestion
        self.displayDetail = displayDetail
        self.displayApprove = displayApprove
    }
}

struct QuestionItem: Identifiable, Hashable, Sendable {
    let id: String
    let question: String
    let detail: String?
    let header: String?
    let options: [QuestionOption]
    let multiSelect: Bool
    let intent: QuestionIntent?
}

struct QuestionBatch: Identifiable, Hashable, Sendable {
    let sessionID: String
    let batchID: String
    let sourceEpoch: String
    let version: UInt64
    let digestHex: String
    let phase: String
    let questions: [QuestionItem]
    let answerable: Bool
    let contentUnavailable: Bool

    var id: String { batchID }
    var sessionId: String { sessionID }
    var batchId: String { batchID }

    var guardValue: QuestionGuard {
        QuestionGuard(
            sessionID: sessionID,
            batchID: batchID,
            sourceEpoch: sourceEpoch,
            version: version,
            digestHex: digestHex,
            phase: phase
        )
    }

    /// True only when the card may offer an answer after explicit review.
    var canAnswer: Bool {
        answerable && !contentUnavailable && guardValue.isAnswerablePhase
    }
}

struct QuestionStamp: Hashable, Sendable {
    let observationEpoch: String
    let revision: UInt64
}

struct QuestionsState: Hashable, Sendable {
    var freshness: QuestionFreshness
    var stamp: QuestionStamp?
    var batches: [QuestionBatch]
    var error: String?
    var truncatedForDisplay: Bool
    var batchCount: UInt64

    init(
        freshness: QuestionFreshness,
        stamp: QuestionStamp?,
        batches: [QuestionBatch],
        error: String?,
        truncatedForDisplay: Bool,
        batchCount: UInt64
    ) {
        self.freshness = freshness
        self.stamp = stamp
        self.batches = batches
        self.error = error
        self.truncatedForDisplay = truncatedForDisplay
        self.batchCount = batchCount
    }

    static let loading = QuestionsState(
        freshness: .loading,
        stamp: nil,
        batches: [],
        error: nil,
        truncatedForDisplay: false,
        batchCount: 0
    )

    /// Convenience construction for fixtures; Core always supplies the display
    /// truncation fields.
    init(
        freshness: QuestionFreshness,
        stamp: QuestionStamp?,
        batches: [QuestionBatch],
        error: String?
    ) {
        self.init(
            freshness: freshness,
            stamp: stamp,
            batches: batches,
            error: error,
            truncatedForDisplay: false,
            batchCount: UInt64(batches.count)
        )
    }

    var isCurrent: Bool { freshness == .current }
}

struct QuestionPage: Hashable, Sendable {
    let batches: [QuestionBatch]
    let nextCursor: String
    let stamp: QuestionStamp?
    let complete: Bool
}

/// One answer supplied by the user for one question.
struct QuestionAnswer: Identifiable, Hashable, Sendable {
    let id: String
    let selected: [String]
    let custom: String?
}

/// Immutable snapshot of the reviewed guard and inputs. Submission compares it
/// with the currently observed batch and refuses a changed or disappeared one.
struct QuestionReview: Hashable, Sendable {
    let guardValue: QuestionGuard
    let answers: [QuestionAnswer]
}

enum QuestionAnswerState: Equatable, Sendable {
    case idle
    case submitting
    case submitted(CommandStatus)
    case uncertain(commandId: String)
    case failed
}

// MARK: - Commands

/// Delivery modes the composer can offer.
enum DeliveryChoice: String, CaseIterable, Hashable, Sendable {
    case send
    case steer
    case queue
}

enum CommandStatus: String, Codable, Sendable {
    case accepted
    case uncertain
    case confirmed
    case rejected
    case cancelled
}

struct CommandReceipt: Identifiable, Hashable, Sendable {
    let commandId: String
    let requestId: String
    var status: CommandStatus
    let delivery: DeliveryChoice?
    /// Committed conversation message id reported by Core, when it already
    /// exists at receipt time. Used to reconcile the optimistic bubble with the
    /// committed echo instead of rendering both.
    var messageId: String? = nil
    /// Delivery id reported by Core for idempotency-aware reconciliation.
    var deliveryId: String? = nil

    var id: String { commandId }
}

// MARK: - Diagnostics

/// One immutable redacted diagnostic capture produced by Core.
///
/// `document` is the only shareable diagnostic artifact: the summary parses it,
/// the full-report view renders it verbatim, and share writes exactly these
/// UTF-8 bytes. Swift never filters, re-serializes or re-redacts it, and it
/// never contains local directory names, OS families or join keys.
struct DiagnosticsCapture: Hashable, Sendable {
    /// The captured document decoded without rewriting it. The full report
    /// renders this value.
    let text: String
    /// Exactly the bytes Core captured. Share writes these bytes verbatim.
    let bytes: Data
    /// Local-only label -> profile-scoped Host identity, used only to resolve
    /// directory decoration. It is never serialized, logged or shared and is
    /// dropped when the capture is replaced.
    let localHostRefs: [String: String]
    let redactionFields: [String]
    let appVersion: String
    let coreVersion: String
}

/// One local-only decoration for a capture's anonymous Host label. The view
/// model resolves it from the selected profile's verified directory binding;
/// these values never enter the captured document or any log.
struct DiagnosticsLocalHost: Equatable, Sendable {
    /// The snapshot-local anonymous label the capture assigned, e.g. `host-1`.
    let label: String
    let displayName: String
    /// The confirmed OS family from the directory, when it is available.
    let osFamily: String?
}

// MARK: - Errors

enum AppErrorCode: String, CaseIterable, Codable, Sendable {
    case invalidInvitation
    case invitationExpired
    case pairingDeclined
    case fingerprintMismatch
    case notPaired
    case revoked
    case hostOffline
    /// The workspace traffic allowance is used up until its cycle resets. The
    /// pairing and credential stay valid; an immediate retry cannot succeed.
    case quotaExhausted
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
    /// The Host speaks an incompatible protocol line. Recovery is an upgrade,
    /// not a retry.
    case protocolVersionIncompatible
    /// The Host does not implement a capability this client requires.
    case unsupportedCapability
    /// The device Keychain is locked or unavailable (for example before the
    /// first unlock after a reboot). Recoverable after unlocking; never a tight
    /// retry loop.
    case keychainUnavailable
    /// The app configuration document is invalid or could not be saved. The
    /// previous committed selection and runtime stay in place.
    case configuration
    /// A history continuation or exact reference is stale, expired or belongs
    /// to another scope or content projection. A fresh traversal is required.
    case staleHistory
    /// Core rejected the request shape. This is not a pairing failure.
    case invalidInput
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
