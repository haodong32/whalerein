// Conversation presentation model. Owns the Host-qualified watch, filters stale
// events, keeps scroll/expansion/draft state stable while output streams, and
// reconciles uncertain sends and stops exactly once.
//
// Lifecycle: the model suspends its watch and flushes the draft when the app
// leaves the foreground, then starts a fresh watch and resyncs the visible
// session when it returns. Approval expiry is server-authoritative: the local
// timer only asks the Host to refresh, so a fast device clock cannot disable a
// still-valid request, while an offline device still shows the request as
// expired and disables decisions.

import Foundation
import Observation

@MainActor
@Observable
final class ConversationModel {
    enum LoadState: Equatable {
        case idle
        case loading
        case loaded
        case failed(AppErrorCode)
    }

    /// The user intent currently being submitted to the service. It is set
    /// synchronously before the awaited call so a second tap in the same
    /// submission window is coalesced instead of issuing another command.
    enum PendingSubmission: Equatable, Sendable {
        case send
        case stop
    }

    let hostId: String
    let sessionId: String
    let sessionTitle: String
    let appLog: AppLog

    var messages: [ConversationMessage] { state.messages }
    var approvals: [Approval] { state.approvals }
    /// Core-owned question facet. Only `current` may establish an empty list.
    /// Exact approval status refreshes keyed by the original approval identity.
    /// The one business state of this screen. Every dimension below projects
    /// from it; the legacy property names stay read-only for existing views and
    /// are removed once each view is rewritten.
    var state = ConversationState()

    var questions: QuestionsState {
        get { state.question.questions }
        set { state.question.questions = newValue }
    }
    var questionReview: QuestionReview? {
        get { state.question.review }
        set { state.question.review = newValue }
    }
    var settledQuestionReviews: [String: QuestionReview] {
        get { state.question.settledReviews }
        set { state.question.settledReviews = newValue }
    }
    var settledQuestionAnswers: [String: QuestionAnswerState] {
        get { state.question.settledAnswers }
        set { state.question.settledAnswers = newValue }
    }
    var answeredQuestionBatchId: String? {
        get { state.question.answeredBatchId }
        set { state.question.answeredBatchId = newValue }
    }
    var questionAnswerState: QuestionAnswerState {
        get { state.question.answer }
        set { state.question.answer = newValue }
    }
    var questionCancelReceipt: QuestionCancelReceipt? {
        get { state.question.cancelReceipt }
        set { state.question.cancelReceipt = newValue }
    }
    var questionErrorKey: L10nKey? {
        get { state.question.errorKey }
        set { state.question.errorKey = newValue }
    }
    var isLoadingTruncatedQuestions: Bool {
        get { state.question.loadingTruncated }
        set { state.question.loadingTruncated = newValue }
    }

    var previewText: String? {
        get { state.previewFacet.text }
        set { state.previewFacet.text = newValue }
    }
    var previewAttemptId: String? {
        get { state.previewFacet.attemptId }
        set { state.previewFacet.attemptId = newValue }
    }
    var reasoningPreviewText: String? {
        get { state.previewFacet.reasoning }
        set { state.previewFacet.reasoning = newValue }
    }
    var liveToolActivities: [ToolActivity] {
        get { state.previewFacet.toolActivities }
        set { state.previewFacet.toolActivities = newValue }
    }

    var approvalStatusRefresh: [String: ApprovalStatusRefresh] {
        get { state.approvalFacet.statusRefresh }
        set { state.approvalFacet.statusRefresh = newValue }
    }
    var approvalClock: Date {
        get { state.approvalFacet.clock }
        set { state.approvalFacet.clock = newValue }
    }
    var approvalRefreshCount: Int {
        get { state.approvalFacet.refreshCount }
        set { state.approvalFacet.refreshCount = newValue }
    }
    var trustedPendingApprovalIds: Set<String> {
        get { state.approvalFacet.trustedPendingIds }
        set { state.approvalFacet.trustedPendingIds = newValue }
    }
    var lastSendOperationId: String? {
        get { state.operation.lastSendOperationId }
        set { state.operation.lastSendOperationId = newValue }
    }
    var operationResult: OperationReceipt? {
        get { state.operation.result }
        set { state.operation.result = newValue }
    }
    var operationErrorKey: L10nKey? {
        get { state.operation.errorKey }
        set { state.operation.errorKey = newValue }
    }
    var operationReadErrorKey: L10nKey? {
        get { state.operation.readErrorKey }
        set { state.operation.readErrorKey = newValue }
    }
    var isRecoveringOperation: Bool {
        get { state.operation.recovering }
        set { state.operation.recovering = newValue }
    }
    var isReadingExactReply: Bool {
        get { state.operation.readingExactReply }
        set { state.operation.readingExactReply = newValue }
    }
    var watchEnded: Bool {
        get { state.watch.ended }
        set { state.watch.ended = newValue }
    }
    var isSuspended: Bool {
        get { state.watch.suspended }
        set { state.watch.suspended = newValue }
    }
    /// True while visible rendering is paused for an inactive or shielded
    /// scene. The watch and its cursor are untouched.
    var isRenderingPaused: Bool {
        get { state.watch.paused }
        set { state.watch.paused = newValue }
    }
    var isReconnecting: Bool {
        get { state.watch.reconnecting }
        set { state.watch.reconnecting = newValue }
    }

    var loadState: LoadState {
        if let error = state.loadError { return .failed(error) }
        if state.isLoaded { return .loaded }
        return state.isLoading ? .loading : .idle
    }
    var errorKey: L10nKey?
    var approvalErrorKey: L10nKey?
    var capabilities: SessionCapabilities? { state.capabilities }

    /// Internal rendering fallback; mutations check `capabilities` directly.
    var activeCapabilities: SessionCapabilities { state.activeCapabilities }
    var sendErrorKey: L10nKey? {
        guard let code = state.commandError else { return nil }
        return L10nKey.errorKey(for: code)
    }
    var lastSendStatus: CommandStatus? {
        guard state.lastCommandKind?.isStop == false else { return nil }
        return state.lastReceipt?.status
    }
    var lastStopStatus: CommandStatus?
    /// Original operation identity and the message-level recovery result for
    /// the last send. Submission status stays separate from these values.
    var inFlightSend: CommandReceipt? {
        if case .uncertain(_, let receipt) = state.lifecycle { return receipt }
        return nil
    }
    var pendingStop: CommandReceipt?
    /// Command submission that has not settled yet. While set, the matching
    /// affordance is disabled and repeated taps are ignored.
    var pendingSubmission: PendingSubmission? {
        guard case .submitted(let command) = state.lifecycle else { return nil }
        return command.kind.isStop ? .stop : .send
    }
    var stopSettled = false
    var resolvingApprovalId: String?
    var lastAppliedSequence = -1
    var expandedBlockIds: Set<String> = []
    var scroll: ScrollAnchorState {
        get { state.viewport }
        set { state.viewport = newValue }
    }
    var scrollRequest: ConversationScrollRequest?
    /// Timestamp used for expiry display. It advances on a timer and on every
    /// server refresh, not by reading `Date()` in the view body.
    /// Number of clock-driven approval refresh attempts. Tests use it to prove
    /// expiry is advanced by the timer rather than by a redraw.
    var eventSubscriptionCount = 0

    // Older committed history is an independent one-shot read; it never
    // replaces the single live watch.
    /// Verified attachment transfers for committed attachment blocks.
    let attachments: AttachmentTransferModel

    var isClosed = false
    var liveMessageIds: Set<String> = []

    var draft: String = "" {
        didSet {
            if oldValue != draft { draftEditID = UUID() }
        }
    }
    var draftEditID = UUID()
    var clearedDraftBeforeRestore: UUID?
    var delivery: DeliveryChoice = .queue
    /// Storage outcome for the composer draft. The in-memory text always stays
    /// usable; these values tell the user whether it is likely to survive a
    /// restart instead of pretending a failed save succeeded.
    var draftLoadErrorKey: L10nKey?
    var draftPersistenceErrorKey: L10nKey?
    var closeDraftFlushErrorKey: L10nKey?
    var closeDraftFlushDidComplete = false

    /// True when the last write (or the close flush) failed, so the visible
    /// draft may not survive a restart.
    var draftMayNotSurviveRestart: Bool {
        draftPersistenceErrorKey != nil || closeDraftFlushErrorKey != nil
    }

    /// One non-blocking composer notice covering both a failed read and a
    /// failed write: in either case the user must not assume the text is safely
    /// stored for the next launch.
    var draftStorageWarningKey: L10nKey? {
        if draftLoadErrorKey != nil || draftMayNotSurviveRestart {
            return .conversationDraftStorageWarning
        }
        return nil
    }

    struct QuestionDraft {
        let guardValue: QuestionGuard
        var selected: [String: Set<String>] = [:]
        var custom: [String: String] = [:]
    }

    struct OptimisticMessage {
        enum DisplayStatus: Equatable { case sending, failed, uncertain, sent }
        var commandId: String?
        var committedMessageId: String?
        var deliveryId: String?
        var preservesPosition = false
        var queuedBehindRun = false
        var displayStatus: DisplayStatus = .sending
        var draftEditID: UUID?

        func matches(_ message: ConversationMessage) -> Bool {
            if let deliveryId, !deliveryId.isEmpty, let committedDelivery = message.deliveryId {
                return deliveryId == committedDelivery
            }
            return committedMessageId == message.messageId
        }
    }

    let service: any SessionService
    let historyService: (any ConversationHistoryService)?
    /// App-level authoritative Host status; the conversation never owns a
    /// second connection state of its own.
    let connectivity: HostConnectivityModel
    /// Queue and wait are independent observations; neither owns the watch.
    let queue: ConversationQueueController
    let wait: ConversationWaitController
    let onStatusChange: (() -> Void)?
    let onFatalError: ((AppErrorCode) -> Void)?
    let onReconnected: (() -> Void)?
    let now: () -> Date

    var consumeTask: Task<Void, Never>?
    var consumeGeneration = 0
    let drafts: DraftService
    let outgoingStore: ConversationOutgoingStore?
    var outgoingScope: SessionContext { SessionContext(hostId: hostId, sessionId: sessionId) }
    var draftLease: DraftService.Lease?
    var draftSaveTask: Task<Void, Never>?
    var closeDraftFlushTask: Task<Void, Never>?
    var approvalExpiryTask: Task<Void, Never>?
    var scrollRequestCounter = 0
    var optimisticMessages: [String: OptimisticMessage] = [:]
    var committedPresentationIDs: [String: String] = [:]
    /// Text submitted with the currently uncertain send. A later confirmation
    /// may only consume the draft that was actually submitted, never a newer
    /// draft the user typed while the response was in flight.
    var inFlightDraftSubmission: DraftService.Submission?
    /// Monotonic epoch for authoritative running/preview state. A Stop receipt
    /// captured before this epoch advanced must not overwrite a newer run.
    var authoritativeRunEpoch = 0
    /// Epoch captured when the pending Stop was submitted, used by both the
    /// method return and a late status event.
    var pendingStopSubmissionEpoch: Int?
    /// Status events for commands whose method response has not arrived yet.
    /// Core can queue `commandStatus` before returning the command view, so the
    /// event may legitimately precede the pending admission.
    var earlyCommandStatuses: [String: CommandReceipt] = [:]
    var earlyCommandStatusOrder: [String] = []
    /// Approvals the Host has confirmed as still pending even though the local
    /// clock says their TTL passed. This is how a fast device clock stops
    /// disabling a valid request without letting a genuinely expired request
    /// stay clickable while offline.
    /// Per-batch answer edits. A draft is kept only while the batch guard is
    /// unchanged, so a changed owner/phase can never inherit a stale selection.
    var questionDrafts: [String: QuestionDraft] = [:]

    init(
        hostId: String,
        sessionId: String,
        sessionTitle: String,
        service: any SessionService,
        connectivity: HostConnectivityModel,
        onStatusChange: (() -> Void)? = nil,
        onFatalError: ((AppErrorCode) -> Void)? = nil,
        onReconnected: (() -> Void)? = nil,
        now: @escaping () -> Date = Date.init,
        drafts: DraftService? = nil,
        outgoingStore: ConversationOutgoingStore? = nil,
        appLog: AppLog = AppLog.shared
    ) {
        self.hostId = hostId
        self.sessionId = sessionId
        self.sessionTitle = sessionTitle
        self.appLog = appLog
        self.service = service
        self.historyService = service as? any ConversationHistoryService
        self.connectivity = connectivity
        self.queue = ConversationQueueController(
            hostId: hostId,
            sessionId: sessionId,
            service: service
        )
        self.wait = ConversationWaitController(
            hostID: hostId,
            sessionID: sessionId,
            service: service
        )
        self.onStatusChange = onStatusChange
        self.onFatalError = onFatalError
        self.onReconnected = onReconnected
        self.now = now
        self.drafts = drafts ?? DraftService(service: service)
        self.outgoingStore = outgoingStore
        self.attachments = AttachmentTransferModel(
            service: service as? any AttachmentTransferService
        )
        self.approvalClock = now()
    }

    // MARK: - Derived state

    var isRunning: Bool { activeCapabilities.running }

    var deliveryChoices: [DeliveryChoice] { DeliveryPolicy.choices(for: activeCapabilities) }

    var showJumpToLatest: Bool { !scroll.isAtLatest || scroll.unreadCount > 0 }

    var canSend: Bool {
        capabilities?.supportsSending == true
            && !composerDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && inFlightSend == nil
            && pendingSubmission == nil
            && connectivity.isOnline(hostId)
            && !watchEnded
            && !isReconnecting
    }

    var canStop: Bool {
        activeCapabilities.running
            && pendingStop == nil
            && pendingSubmission == nil
    }

    var questionBatches: [QuestionBatch] { questions.batches }

    var questionsFreshness: QuestionFreshness { questions.freshness }

    var questionEmptyIsCurrent: Bool {
        questions.isCurrent && questions.batches.isEmpty
    }

    var hasPendingQuestions: Bool {
        questions.isCurrent && !questions.batches.isEmpty
    }

    var canInteractWithQuestions: Bool {
        questions.isCurrent && !watchEnded && connectivity.isOnline(hostId)
            && questionAnswerState != .submitting
    }

    /// An uncertain answer still owns its cancel identity. Do not let another
    /// batch replace it before the original attempt settles.
    var hasUncertainQuestionAnswer: Bool {
        if case .uncertain = questionAnswerState { return true }
        return false
    }

    var pendingApprovals: [Approval] {
        approvals.filter { $0.state == .pending }
    }

    var sendStatusKey: L10nKey? {
        if inFlightSend?.status == .uncertain { return .conversationSendUncertain }
        guard let lastSendStatus else { return nil }
        switch lastSendStatus {
        case .accepted:
            return .conversationSendAccepted
        case .uncertain:
            return .conversationSendUncertain
        case .confirmed:
            return .conversationSendAccepted
        case .rejected:
            return .conversationSendRejected
        case .cancelled:
            return .errorCancelled
        }
    }

    var stopStatusKey: L10nKey? {
        guard let lastStopStatus else { return nil }
        switch lastStopStatus {
        case .uncertain, .accepted:
            return .conversationStopPending
        case .confirmed:
            return .conversationStopConfirmed
        case .rejected:
            return .errorConflict
        case .cancelled:
            return .errorCancelled
        }
    }

    /// Message-level result for the original send. Submission receipt
    /// (`sendStatusKey`) stays separate from confirmation and content reads.
    var operationStatusKey: L10nKey? {
        guard let operationResult else { return nil }
        switch operationResult.status {
        case .submitted: return .conversationOperationSubmitted
        case .accepted: return .conversationOperationAccepted
        case .uncertain: return .conversationOperationUncertain
        case .failed: return .conversationOperationFailed
        case .confirmed: return .conversationOperationConfirmed
        }
    }

    var operationInputRequired: Bool { operationResult?.inputKinds != nil }

    var canRecoverSend: Bool {
        lastSendOperationId != nil && !isRecoveringOperation && !watchEnded
    }

    var canReadExactReply: Bool {
        operationResult?.canReadExactReply == true && !isReadingExactReply
    }

    var operationReferenceText: String? { operationResult?.confirmedReference?.messageId }

    var livePreview: String? {
        guard let previewText, !previewText.isEmpty else { return nil }
        return previewText
    }

    /// Reason a pending card's decision controls are disabled. Offline decisions
    /// are refused with an explicit message instead of failing silently.
    var approvalActionDisabledReasonKey: L10nKey? {
        if watchEnded || !connectivity.isOnline(hostId) { return .approvalOffline }
        if resolvingApprovalId != nil { return .approvalBusy }
        return nil
    }

    func isExpanded(_ blockId: String) -> Bool { expandedBlockIds.contains(blockId) }

    func isApprovalExpired(_ approval: Approval) -> Bool {
        if approval.state == .expired { return true }
        guard approval.state == .pending else { return false }
        if trustedPendingApprovalIds.contains(approval.approvalId) { return false }
        return approvalClock.timeIntervalSince1970 * 1000
            >= Double(approval.expiresAtUnixMs)
    }

    func isApprovalActionable(_ approval: Approval) -> Bool {
        approval.state == .pending
            && !isApprovalExpired(approval)
            && resolvingApprovalId == nil
            && connectivity.isOnline(hostId)
            && !watchEnded
            && approvalStatusRefresh[approval.approvalId] != .refreshing
    }
}
