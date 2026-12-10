// Thin bridge between the Rust application state machine and SwiftUI.
//
// The bridge owns no business policy: it stores the immutable store snapshots it
// receives, applies the high-frequency preview deltas, and forwards user intents
// to `MobileAppController`. Every rule (delivery choice, effective model, history
// merge, approvals, recovery) is decided in Core's `app_state` module.

import Foundation
import Observation
import WhaleReinMobile

/// Streaming reply state assembled from `LiveDelta` values.
///
/// Committed messages always arrive through a `ConversationSnapshot`; the
/// preview is the only value the shell assembles from deltas.
struct LiveReplyState: Sendable {
    var attemptId: String?
    var text: String = ""
    var reasoning: String = ""
    var tools: [ToolView] = []
    var incomplete = false

    var isEmpty: Bool { text.isEmpty && reasoning.isEmpty && tools.isEmpty }

    mutating func reset() {
        self = LiveReplyState()
    }
}

/// A service that can provide the shared Rust controller for auxiliary reads.
@MainActor
protocol AppStateProviding: AnyObject {
    func appStateBridge(hostId: String, sessionId: String) -> AppStateBridge?

    /// Whether pairing runs through the shared controller. Fixture services
    /// keep their scripted pairing behind `SessionService`; the live service
    /// uses the controller and therefore the shell snapshot.
    var pairingUsesAppState: Bool { get }
}

extension AppStateProviding {
    var pairingUsesAppState: Bool { false }
}

@MainActor
@Observable
final class AppStateBridge {
    private(set) var shell: ShellSnapshot?
    private(set) var sessionList: SessionListSnapshot?
    private(set) var conversation: ConversationSnapshot?
    private(set) var sessionManagement: SessionManagementSnapshot?
    private(set) var attachments: AttachmentsSnapshot?
    private(set) var diagnostics: DiagnosticsSnapshot?
    private(set) var live = LiveReplyState()
    private(set) var lastErrorCode: ErrorCode?
    /// App-owned root directory for staged attachment downloads on the active instance.
    var dataDirectory: URL = AppStorageLocations.applicationSupportDirectory()
    /// UI-only agent filter in the session switcher (`nil` shows all agents).
    var selectedAgentId: String?
    /// UI-only conversation view state (disclosure toggles, draft text, in-flight flags).
    var openSessionTitle: String = ""
    var draftText: String = ""
    var selectedDelivery: AppDeliveryChoice?
    var expandedBlockIds: Set<String> = []
    var isSending = false
    var resolvingApprovalId: String?
    var submittingQuestionBatchId: String?
    var conversationActionError: L10nKey?
    /// Called after each snapshot is applied, for auxiliary projections.
    @ObservationIgnored private var snapshotObservers: [UUID: (StoreSnapshot) -> Void] = [:]
    @ObservationIgnored private var deltaObservers: [UUID: (LiveDelta) -> Void] = [:]
    /// Pairing attempts waiting for a prompt or terminal outcome. The Rust
    /// controller publishes both through the shell projection.
    @ObservationIgnored private var pairingWaiters: [UUID: PairingWaiter] = [:]

    private struct PairingWaiter {
        let predicate: (PairingSnapshot) -> Bool
        let continuation: CheckedContinuation<PairingSnapshot, Error>
        let timeout: Task<Void, Never>
    }

    @discardableResult
    func addSnapshotObserver(_ observer: @escaping (StoreSnapshot) -> Void) -> UUID {
        let id = UUID()
        snapshotObservers[id] = observer
        return id
    }

    func removeSnapshotObserver(_ id: UUID) {
        snapshotObservers.removeValue(forKey: id)
    }

    @discardableResult
    func addDeltaObserver(_ observer: @escaping (LiveDelta) -> Void) -> UUID {
        let id = UUID()
        deltaObservers[id] = observer
        return id
    }

    func removeDeltaObserver(_ id: UUID) {
        deltaObservers.removeValue(forKey: id)
    }

    private let controllerHandle: ControllerHandle
    private var controller: MobileAppController { controllerHandle.controller }
    private var observer: BridgeObserver?
    private var subscription: UInt64?

    private nonisolated static let coreQueue = DispatchQueue(
        label: "com.whalerein.ios.core-lifecycle",
        qos: .default
    )

    private final class ControllerHandle: @unchecked Sendable {
        private let reference: Unmanaged<MobileAppController>
        var controller: MobileAppController { reference.takeUnretainedValue() }

        init(_ controller: MobileAppController) {
            reference = .passRetained(controller)
        }

        deinit {
            let reference = self.reference
            AppStateBridge.coreQueue.async { reference.release() }
        }
    }

    init(controller: MobileAppController) {
        self.controllerHandle = ControllerHandle(controller)
        let observer = BridgeObserver()
        self.observer = observer
        observer.bridge = self
        subscription = controller.subscribe(observer: observer)
        apply(controller.snapshot(scope: .all))
    }

    /// Opens a live Rust controller off the main actor.
    static func open(
        configPath: URL,
        diagnosticSink: (any CoreDiagnosticSink)? = nil,
        secretStore: @escaping @Sendable () throws -> any SecretStore
    ) async throws -> AppStateBridge {
        do {
            let handle: ControllerHandle = try await withCheckedThrowingContinuation { continuation in
                coreQueue.async {
                    continuation.resume(with: Result {
                        let store = try secretStore()
                        let context = diagnosticSink.map { DiagnosticContext(sink: $0) }
                        let controller = try MobileAppController.open(
                            configPath: configPath.path,
                            secretStore: store,
                            diagnosticContext: context,
                            platformTrust: nil
                        )
                        return ControllerHandle(controller)
                    })
                }
            }
            return AppStateBridge(controllerHandle: handle)
        } catch let error as FfiError {
            throw SessionServiceError(Self.appErrorCode(error.code))
        }
    }

    private init(controllerHandle: ControllerHandle) {
        self.controllerHandle = controllerHandle
        let observer = BridgeObserver()
        self.observer = observer
        observer.bridge = self
        subscription = controllerHandle.controller.subscribe(observer: observer)
        apply(controllerHandle.controller.snapshot(scope: .all))
    }

    nonisolated static func appErrorCode(_ error: AppError) -> AppErrorCode {
        appErrorCode(error.code)
    }

    nonisolated static func appErrorCode(_ code: ErrorCode) -> AppErrorCode {
        switch code {
        case .invalidInput: return .invalidInput
        case .notPaired: return .notPaired
        case .notFound: return .unavailable
        case .revoked: return .revoked
        case .hostOffline: return .hostOffline
        case .quotaExhausted: return .quotaExhausted
        case .timeout: return .timeout
        case .cancelled: return .cancelled
        case .conflict, .staleCatalog: return .conflict
        case .unsupported: return .unsupportedCapability
        case .protocolIncompatible: return .protocolVersionIncompatible
        case .unauthorized, .authenticationRequired, .authorizationExpired:
            return .unavailable
        case .notOpen, .unknownScenario: return .invalidInput
        case .selectionRequired, .instanceUnavailable: return .unavailable
        case .approvalDigestMismatch, .unknownResult, .payloadTooLarge,
             .rateLimited, .channelMismatch, .unavailable, .hostRejected,
             .internal, .other:
            return .internalError
        }
    }

    /// Build a deterministic scenario bridge for Debug, previews and tests.
    static func scenario(_ id: String) throws -> AppStateBridge {
        AppStateBridge(controller: try MobileAppController.scenario(scenarioId: id))
    }

    /// Build a controller from a JSON fixture catalog snapshot.
    static func fixture(_ json: String) throws -> AppStateBridge {
        AppStateBridge(controller: try MobileAppController.fixture(json: json))
    }

    var scenarioId: String? {
        controller.scenarioId()
    }

    /// Dispatch one intent. Snapshots arrive through the observer; a missing
    /// event is repaired by a full refresh after the call returns.
    func dispatch(_ action: AppAction) async throws {
        let controller = self.controller
        do {
            try await Task.detached(priority: .userInitiated) {
                try controller.dispatch(action: action)
            }.value
            lastErrorCode = nil
        } catch {
            lastErrorCode = (error as? FfiError)?.code
            throw error
        }
    }

    func dispatchIgnoringFailure(_ action: AppAction) {
        Task { try? await dispatch(action) }
    }

    func refreshAll() {
        apply(controller.snapshot(scope: .all))
    }

    /// Re-read one store synchronously after a dispatch.
    ///
    /// Observer callbacks hop to the main actor asynchronously, so a caller
    /// that needs the exact post-dispatch projection reads it here instead of
    /// racing the callback.
    func refresh(_ scope: StoreScope) {
        apply(controller.snapshot(scope: scope))
    }

    /// Map any FFI or legacy service error to its localized error key.
    static func errorKey(for error: Error) -> L10nKey {
        if let serviceError = error as? SessionServiceError {
            return L10nKey.errorKey(for: serviceError.code)
        }
        if let ffiError = error as? FfiError {
            return L10nKey.errorKey(for: Self.appErrorCode(ffiError.code))
        }
        return .errorInternal
    }

    static func attachmentErrorKey(for error: AppError?) -> L10nKey? {
        guard let code = error?.code else { return nil }
        switch code {
        case .conflict: return .conversationAttachmentConflict
        case .hostRejected, .unauthorized: return .conversationAttachmentIntegrity
        case .unavailable, .notFound: return .conversationAttachmentUnavailable
        case .unsupported: return .errorUnsupportedCapability
        case .cancelled: return .conversationAttachmentCancelled
        default: return .conversationAttachmentFailed
        }
    }

    func attachmentTransfer(for ref: String) -> AttachmentTransfer? {
        attachments?.transfers.first(where: { $0.attachmentRef == ref })
    }

    // MARK: - Host connectivity

    func hasHostSnapshot(_ hostId: String) -> Bool {
        guard let host = shell?.hosts.first(where: { $0.hostId == hostId }) else { return false }
        return host.connectionState != nil || host.connectionCode != nil
    }

    func hostStatus(for hostId: String) -> HostConnectionStatus {
        guard let host = shell?.hosts.first(where: { $0.hostId == hostId }),
              let state = host.connectionState
        else { return .unknown }
        return HostConnectionStatus(state: state, code: host.connectionCode)
    }

    func hostStatus(for hostId: String, fallbackOnline: Bool) -> HostConnectionStatus {
        guard hasHostSnapshot(hostId) else {
            return fallbackOnline ? .connected : .offline
        }
        return hostStatus(for: hostId)
    }

    func startHostMonitor(hostIds: [String]) {
        dispatchIgnoringFailure(.startHostMonitor(hostIds: hostIds))
    }

    func stopHostMonitor() {
        dispatchIgnoringFailure(.stopHostMonitor)
    }

    // MARK: - Session list

    var sessionHostId: String { sessionList?.hostId ?? "" }

    var sessionRows: [SessionRow] { sessionList?.rows ?? [] }

    var visibleSessions: [SessionRow] {
        let rows = sessionRows
        guard let selectedAgentId else { return rows }
        return rows.filter { $0.agentId == selectedAgentId }
    }

    var workspaceGroups: [WorkspaceGroupView] {
        guard let list = sessionList else { return [] }
        guard let selectedAgentId else { return list.groups }
        let visibleIds = Set(visibleSessions.map(\.sessionId))
        return list.groups.compactMap { group in
            let ids = group.sessionIds.filter { visibleIds.contains($0) }
            guard !ids.isEmpty else { return nil }
            return WorkspaceGroupView(id: group.id, name: group.name, path: group.path, sessionIds: ids)
        }
    }

    func sessions(in group: WorkspaceGroupView) -> [SessionRow] {
        let byId = Dictionary(uniqueKeysWithValues: visibleSessions.map { ($0.sessionId, $0) })
        return group.sessionIds.compactMap { byId[$0] }
    }

    var sessionAgents: [AppSessionAgent] {
        guard let mgmt = sessionManagement, mgmt.agentsHostId == sessionHostId else { return [] }
        return mgmt.agents
    }

    func agentName(for session: SessionRow) -> String? {
        guard let id = session.agentId else { return nil }
        return sessionAgents.first { $0.agentId == id }?.name
    }

    func loadSessions(hostId: String) async {
        try? await dispatch(.loadSessions(hostId: hostId))
        refresh(.sessionList)
    }

    func setShowsArchived(_ shows: Bool) {
        dispatchIgnoringFailure(.setShowsArchived(showsArchived: shows))
    }

    func loadSessionAgents(hostId: String) async {
        try? await dispatch(.loadSessionAgents(hostId: hostId))
        refresh(.sessionManagement)
    }

    // MARK: - Session management

    func canCreateSession(hostId: String) -> Bool {
        guard let mgmt = sessionManagement, mgmt.agentsHostId == hostId || mgmt.hostId == hostId else {
            return false
        }
        return mgmt.canCreate
    }

    func createSupportKnown(hostId: String) -> Bool {
        guard let mgmt = sessionManagement, mgmt.agentsHostId == hostId || mgmt.hostId == hostId else {
            return false
        }
        return mgmt.createSupportedKnown
    }

    func agents(for hostId: String) -> [AppSessionAgent] {
        guard let mgmt = sessionManagement, mgmt.agentsHostId == hostId else { return [] }
        return mgmt.agents
    }

    func loadCreateSupport(hostId: String) async {
        try? await dispatch(.loadSessionCreateSupport(hostId: hostId))
        try? await dispatch(.loadSessionCreateAgents(hostId: hostId))
        refresh(.sessionManagement)
    }

    func loadSessionDetails(hostId: String, sessionId: String) async {
        try? await dispatch(.loadSessionDetails(session: SessionRef(hostId: hostId, sessionId: sessionId)))
        refresh(.sessionManagement)
    }

    func loadSessionModel(hostId: String, sessionId: String) async {
        let ref = SessionRef(hostId: hostId, sessionId: sessionId)
        try? await dispatch(.loadSessionModelCatalog(session: ref))
        try? await dispatch(.loadSessionModel(session: ref))
        refresh(.sessionManagement)
    }

    func selectModel(
        hostId: String,
        sessionId: String,
        provider: String,
        model: String,
        effort: String?
    ) async {
        try? await dispatch(.selectModelAt(
            session: SessionRef(hostId: hostId, sessionId: sessionId),
            provider: provider,
            model: model,
            effort: effort
        ))
        refresh(.sessionManagement)
    }

    func createSession(hostId: String, request: SessionCreateRequest) async {
        try? await dispatch(.createSession(hostId: hostId, request: request))
        refresh(.sessionManagement)
    }

    func forkSession(hostId: String, sessionId: String) async {
        try? await dispatch(.forkSessionAt(session: SessionRef(hostId: hostId, sessionId: sessionId)))
        refresh(.sessionManagement)
    }

    // MARK: - Conversation

    var openHostId: String { conversation?.session?.hostId ?? "" }
    var openSessionId: String { conversation?.session?.sessionId ?? "" }

    var effectiveDelivery: AppDeliveryChoice {
        let available = conversation?.delivery.choices ?? [.queue]
        if let selected = selectedDelivery, available.contains(selected) { return selected }
        if let rustSelected = conversation?.delivery.selected, available.contains(rustSelected) {
            return rustSelected
        }
        return conversation?.delivery.defaultChoice ?? available.first ?? .queue
    }

    var canSendDraft: Bool {
        guard let conv = conversation else { return false }
        return conv.composer.canSend
            && !draftText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !isSending
            && !conv.watch.ended
            && !conv.watch.reconnecting
            && hostStatus(for: openHostId, fallbackOnline: true).isOnline
    }

    var isConversationRunning: Bool {
        conversation?.queue?.running ?? false
    }

    func toggleBlockExpansion(_ blockId: String) {
        if expandedBlockIds.contains(blockId) {
            expandedBlockIds.remove(blockId)
        } else {
            expandedBlockIds.insert(blockId)
        }
    }

    func openConversation(hostId: String, sessionId: String, title: String) async {
        openSessionTitle = title
        expandedBlockIds.removeAll()
        conversationActionError = nil
        let ref = SessionRef(hostId: hostId, sessionId: sessionId)
        do {
            try await dispatch(.openConversation(session: ref))
            refresh(.conversation)
            try? await dispatch(.loadDraft(session: ref))
            refresh(.conversation)
            draftText = conversation?.draft ?? ""
            selectedDelivery = conversation?.delivery.selected ?? conversation?.delivery.defaultChoice
        } catch {
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func closeConversation() {
        let hostId = openHostId
        let sessionId = openSessionId
        let text = draftText
        if !hostId.isEmpty, !sessionId.isEmpty {
            let ref = SessionRef(hostId: hostId, sessionId: sessionId)
            if text.isEmpty {
                dispatchIgnoringFailure(.clearDraft(session: ref))
            } else {
                dispatchIgnoringFailure(.saveDraft(session: ref, text: text))
            }
        }
        dispatchIgnoringFailure(.closeConversation)
    }

    func saveDraftDebounced() {
        let hostId = openHostId
        let sessionId = openSessionId
        guard !hostId.isEmpty, !sessionId.isEmpty else { return }
        let ref = SessionRef(hostId: hostId, sessionId: sessionId)
        let text = draftText
        if text.isEmpty {
            dispatchIgnoringFailure(.clearDraft(session: ref))
        } else {
            dispatchIgnoringFailure(.saveDraft(session: ref, text: text))
        }
    }

    func sendDraft() async {
        let text = draftText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty, !isSending else { return }
        isSending = true
        conversationActionError = nil
        defer { isSending = false }
        let choice = effectiveDelivery
        do {
            try await dispatch(.sendMessage(text: text, delivery: choice))
            draftText = ""
            refresh(.conversation)
        } catch {
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func interruptTurn() async {
        conversationActionError = nil
        do {
            try await dispatch(.interrupt)
            refresh(.conversation)
        } catch {
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func loadOlderHistory() async {
        do {
            try await dispatch(.loadOlderHistory)
            refresh(.conversation)
        } catch {
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func resolveApproval(id: String, allow: Bool) async {
        guard resolvingApprovalId == nil else { return }
        resolvingApprovalId = id
        conversationActionError = nil
        defer { resolvingApprovalId = nil }
        do {
            try await dispatch(allow ? .approve(approvalId: id) : .reject(approvalId: id))
            refresh(.conversation)
        } catch {
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func answerQuestions(batchId: String, answers: [QuestionAnswerInput]) async {
        guard submittingQuestionBatchId == nil else { return }
        submittingQuestionBatchId = batchId
        conversationActionError = nil
        defer { submittingQuestionBatchId = nil }
        do {
            try await dispatch(.answerQuestions(batchId: batchId, answers: answers))
            refresh(.conversation)
        } catch {
            conversationActionError = Self.errorKey(for: error)
        }
    }

    func performQueueAction(itemId: String, action: QueueItemAction, text: String? = nil) async {
        conversationActionError = nil
        do {
            try await dispatch(.queueAction(itemId: itemId, action: action, text: text))
            refresh(.conversation)
        } catch {
            conversationActionError = Self.errorKey(for: error)
        }
    }

    /// Read one persisted draft without projecting it into the open
    /// conversation.
    func readDraft(hostId: String, sessionId: String) throws -> String? {
        try controller.readDraft(hostId: hostId, sessionId: sessionId)
    }

    // MARK: - Pairing

    /// Start a Standalone pairing attempt and wait for the confirmed Host.
    ///
    /// The Rust controller dispatches the attempt and publishes the prompt in
    /// the shell projection; Core's synchronous decision callback never reaches
    /// the caller. A failed or timed-out attempt is reported as a
    /// `SessionServiceError` carrying the terminal code.
    func pair(invitation: String) async throws -> PairingPrompt {
        do {
            try await dispatch(.pairingStart(invitation: invitation))
        } catch {
            throw pairingError(error)
        }
        let pairing: PairingSnapshot
        do {
            pairing = try await waitForPairing(
                where: { $0.prompt != nil || $0.outcome != nil },
                timeout: .seconds(20)
            )
        } catch {
            // Fence the attempt so a later retry is not refused as running.
            try? await dispatch(.pairingCancel)
            throw pairingError(error)
        }
        guard let prompt = pairing.prompt else {
            throw SessionServiceError(
                Self.pairingErrorCode(pairing.outcome?.code)
            )
        }
        guard let accessURL = URL(string: prompt.accessUrl) else {
            throw SessionServiceError(.invalidInvitation)
        }
        return PairingPrompt(
            hostId: prompt.hostId,
            accessURL: accessURL,
            fingerprint: prompt.fingerprint,
            fingerprintDisplay: prompt.fingerprintDisplay,
            displayName: prompt.displayName,
            osFamily: prompt.osFamily,
            expiresAt: Date(
                timeIntervalSince1970: Double(prompt.expiresAtUnixMs) / 1000
            )
        )
    }

    /// Answer the pending prompt and, on approval, wait for the terminal Host.
    func decidePairing(approved: Bool, expectedFingerprint: String?) async throws {
        do {
            try await dispatch(.pairingDecide(
                approved: approved,
                expectedFingerprint: expectedFingerprint
            ))
        } catch {
            throw pairingError(error)
        }
        guard approved else { return }
        let pairing: PairingSnapshot
        do {
            pairing = try await waitForPairing(
                where: { $0.outcome != nil },
                timeout: .seconds(610)
            )
        } catch {
            throw pairingError(error)
        }
        if let hostId = pairing.outcome?.hostId, !hostId.isEmpty { return }
        throw SessionServiceError(Self.pairingErrorCode(pairing.outcome?.code))
    }

    /// Reject the pending prompt and abort the attempt.
    func cancelPairing() async {
        try? await dispatch(.pairingCancel)
    }

    private func pairingError(_ error: Error) -> Error {
        if let error = error as? SessionServiceError { return error }
        if let error = error as? FfiError {
            return SessionServiceError(Self.appErrorCode(error.code))
        }
        return error
    }

    static func pairingErrorCode(_ code: String?) -> AppErrorCode {
        switch code {
        case "timeout": return .timeout
        case "cancelled": return .cancelled
        case "host_fingerprint_mismatch", "security_error": return .fingerprintMismatch
        case "invalid_argument", "invalid_input": return .invalidInvitation
        case "host_offline": return .hostOffline
        case "revoked": return .revoked
        case "conflict": return .conflict
        case "unavailable": return .unavailable
        case "not_paired": return .notPaired
        case nil: return .internalError
        default: return .internalError
        }
    }

    /// Wait until the latest shell pairing projection matches `predicate`.
    private func waitForPairing(
        where predicate: @escaping (PairingSnapshot) -> Bool,
        timeout: Duration
    ) async throws -> PairingSnapshot {
        if let current = shell?.pairing, predicate(current) {
            return current
        }
        let id = UUID()
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                if let current = self.shell?.pairing, predicate(current) {
                    continuation.resume(returning: current)
                    return
                }
                let timeoutTask = Task { @MainActor [weak self] in
                    try? await Task.sleep(for: timeout)
                    guard !Task.isCancelled else { return }
                    self?.resolvePairingWaiter(
                        id,
                        with: .failure(SessionServiceError(.timeout))
                    )
                }
                pairingWaiters[id] = PairingWaiter(
                    predicate: predicate,
                    continuation: continuation,
                    timeout: timeoutTask
                )
            }
        } onCancel: {
            Task { @MainActor [weak self] in
                self?.resolvePairingWaiter(id, with: .failure(CancellationError()))
            }
        }
    }

    private func resolvePairingWaiter(
        _ id: UUID,
        with result: Result<PairingSnapshot, Error>
    ) {
        guard let waiter = pairingWaiters.removeValue(forKey: id) else { return }
        waiter.timeout.cancel()
        switch result {
        case .success(let snapshot): waiter.continuation.resume(returning: snapshot)
        case .failure(let error): waiter.continuation.resume(throwing: error)
        }
    }

    private func resolvePairingWaiters(_ pairing: PairingSnapshot) {
        let ready = pairingWaiters.compactMap { id, waiter in
            waiter.predicate(pairing) ? id : nil
        }
        for id in ready {
            resolvePairingWaiter(id, with: .success(pairing))
        }
    }

    func apply(_ snapshot: StoreSnapshot) {
        switch snapshot {
        case let .shell(value): shell = value
        case let .sessionList(value): sessionList = value
        case let .conversation(value): conversation = value
        case let .sessionManagement(value): sessionManagement = value
        case let .attachments(value): attachments = value
        case let .diagnostics(value): diagnostics = value
        case let .all(value):
            shell = value.shell
            sessionList = value.sessionList
            conversation = value.conversation
            sessionManagement = value.sessionManagement
            attachments = value.attachments
            diagnostics = value.diagnostics
        }
        if let shell {
            resolvePairingWaiters(shell.pairing)
        }
        for observer in snapshotObservers.values {
            observer(snapshot)
        }
    }

    func apply(_ delta: LiveDelta) {
        switch delta {
        case let .textDelta(_, attemptId, blockId, chunk, replace, incomplete):
            applyText(
                attemptId: attemptId,
                blockId: blockId,
                chunk: chunk,
                replace: replace,
                incomplete: incomplete,
                reasoning: false
            )
        case let .reasoningDelta(_, attemptId, blockId, chunk, replace, incomplete):
            applyText(
                attemptId: attemptId,
                blockId: blockId,
                chunk: chunk,
                replace: replace,
                incomplete: incomplete,
                reasoning: true
            )
        case let .toolDelta(_, callId, name, summary, state, progress, failureCode):
            let view = ToolView(
                callId: callId,
                name: name,
                summary: summary,
                state: state,
                progress: progress,
                failureCode: failureCode
            )
            if let index = live.tools.firstIndex(where: { $0.callId == callId }) {
                live.tools[index] = view
            } else {
                live.tools.append(view)
            }
        case let .attemptEnded(_, attemptId, _, committed):
            guard live.attemptId == attemptId else { return }
            if committed {
                live.reset()
            } else {
                live.incomplete = true
            }
        case .messageCommitted(_, _):
            live.reset()
        default:
            break
        }
            notifyDelta(delta)
    }

    private func notifyDelta(_ delta: LiveDelta) {
        for observer in deltaObservers.values {
            observer(delta)
        }
    }

    private func applyText(
        attemptId: String,
        blockId: String,
        chunk: String,
        replace: Bool,
        incomplete: Bool,
        reasoning: Bool
    ) {
        if live.attemptId != attemptId {
            live.reset()
            live.attemptId = attemptId
        }
        _ = blockId
        if reasoning {
            live.reasoning = replace ? chunk : live.reasoning + chunk
        } else {
            live.text = replace ? chunk : live.text + chunk
        }
        live.incomplete = incomplete
    }
}

/// Receives controller events on the Rust dispatch thread and hops to the main
/// actor before touching bridge state.
private final class BridgeObserver: NSObject, AppStateObserver, @unchecked Sendable {
    weak var bridge: AppStateBridge?

    func onSnapshot(snapshot: StoreSnapshot) {
        Task { @MainActor [weak bridge] in
            bridge?.apply(snapshot)
        }
    }

    func onDelta(delta: LiveDelta) {
        
        Task { @MainActor [weak bridge] in
            bridge?.apply(delta)
        }
    }
}

extension WorkspaceGroupView: @retroactive Identifiable {}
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
