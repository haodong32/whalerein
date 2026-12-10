// Scenario previews and tests use this service to drive the same presentation
// models as LiveSessionService with deterministic events and no network.

import Foundation
import WhaleReinMobile

@MainActor
final class FixtureSessionService: SessionService {
    let instanceId: String
    let coreRevision: String = FixtureCatalog.coreRevision
    var appVersion: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "0.1.0"
    }

    /// Authoritative Host connection fixtures behind the app-level monitor.
    private var hostConnections: [String: HostConnectionSnapshot] = [:]
    private var monitoredHostIds: [String] = []

    var hasOfflineHostConnection: Bool {
        monitoredHostIds.contains { hostConnections[$0]?.state == "offline" }
    }

    let options: LaunchOptions
    private let clock: FixtureClock
    private let draftStore: any DraftStore
    let operationJournal = FixtureOperationJournal()
    /// Deterministic Cloud sign-in/directory state; implemented by the Cloud
    /// account extension in FixtureCloudAccount.swift.
    let cloudState: FixtureCloudAccountState
    /// Deterministic state and outcomes for the session-management adapter.
    let sessionManagement: FixtureSessionManagementState
    /// Service mode of the fixture instance, so status fixtures can distinguish
    /// Cloud from Standalone without reading the app document.
    let serviceKind: AppService
    /// Default computer selected through the same Core-backed contract as live.
    var defaultHostId: String?

    var paired: Bool
    var revoked = false
    private var revokedReported = false
    private var pendingPrompt: PairingPrompt?
    private var pendingInvitation: String?
    var activeWatch: SessionContext?
    private var commandCounter = 0
    private var didStream = false
    private var didSimulateApprovalChange = false
    private var didReturnUncertain = false
    var didFailOlderFixturePage = false
    private var runningSessions: Set<String> = []
    /// One shared bridge per host/session so deltas reach the same observers.
    private var bridgeCache: [String: AppStateBridge] = [:]
    var messagesBySession: [String: [ConversationMessage]] = [:]
    /// Deterministic history projection and attachment transfer fixture.
    var fixtureProjection = "fixture-projection"
    let fixtureAttachments = FixtureAttachmentTransfers()
    private var approvalsBySession: [String: Approval] = [:]
    private var questionBatchesBySession: [String: [QuestionBatch]] = [:]
    private var questionRevisionBySession: [String: UInt64] = [:]
    private var questionInitializedSessions: Set<String> = []
    private var openQuestionCommands: Set<String> = []
    private var queueBySession: [String: QueueSnapshot] = [:]
    private var queueReadFails = false
    private var queueMutations: [(itemID: String, action: QueueAction, text: String)] = []
    private var streamTask: Task<Void, Never>?
    private var settlementTasks: [Task<Void, Never>] = []
    private var lifecycleTasks: [Task<Void, Never>] = []
    private var didEmitLifecycleEvents = false

    /// Recovery reads must not fabricate results before pairing.
    var isPairedForRecovery: Bool { paired }
    var isRevokedForRecovery: Bool { revoked }

    init(
        options: LaunchOptions = LaunchOptions(),
        clock: FixtureClock = SystemFixtureClock(),
        draftStore: any DraftStore,
        initiallyPaired: Bool = false,
        instanceId: String = "fixtures",
        sessionManagement: FixtureSessionManagementState? = nil,
        serviceKind: AppService = .cloud
    ) {
        self.instanceId = instanceId
        self.options = options
        self.clock = clock
        self.draftStore = draftStore
        self.cloudState = FixtureCloudAccountState(options: options)
        self.serviceKind = serviceKind
        self.defaultHostId = nil
        self.paired = initiallyPaired
        self.sessionManagement = sessionManagement ?? FixtureSessionManagementState()
    }

    // MARK: - Host connection

    /// Fixtures are connected by default so the chrome and the host rows can be
    /// exercised without a broker. A lifecycle scenario can override the
    /// snapshot before the app-level monitor starts.
    func hostConnection(hostId: String) -> HostConnectionSnapshot? {
        guard paired, !revoked else { return nil }
        if let snapshot = hostConnections[hostId] { return snapshot }
        return HostConnectionSnapshot(
            hostId: hostId,
            state: "connected",
            code: nil,
            sinceUnixMs: Self.fixtureTimestamp(clock.now())
        )
    }

    func startHostMonitor(hostIds: [String]) {
        monitoredHostIds = hostIds
        for hostId in hostIds {
            guard paired else { continue }
        }
        // The scripted offline transition is Host-scoped, not conversation
        // scoped: it must arrive even though the app only observes the Host.
        if options.offlineOnOpen, let hostId = hostIds.first {
            let task = Task { [weak self] in
                guard let self else { return }
                await self.clock.sleep(for: .milliseconds(180))
                guard !Task.isCancelled else { return }
                self.publishHostConnection(hostId: hostId, state: "offline")
            }
            lifecycleTasks.append(task)
        }
    }

    func stopHostMonitor() {
        monitoredHostIds.removeAll()
    }

    private func publishHostConnection(hostId: String, state: String, code: String? = nil) {
        let snapshot = HostConnectionSnapshot(
            hostId: hostId,
            state: state,
            code: code,
            sinceUnixMs: Self.fixtureTimestamp(clock.now())
        )
        hostConnections[hostId] = snapshot
    }

    private static func fixtureTimestamp(_ date: Date) -> UInt64 {
        UInt64(max(0, Int64(date.timeIntervalSince1970 * 1000)))
    }

    // MARK: - Pairing

    func pairingStart(invitation: String) async throws -> PairingPrompt {
        if revoked { throw SessionServiceError(.revoked) }
        // Resume the same attempt when the original response was lost.
        if let pending = pendingPrompt, pendingInvitation == invitation {
            return pending
        }
        if options.slowPairing {
            await clock.sleep(for: .milliseconds(1_500))
        }
        switch InvitationParser.parse(invitation, now: clock.now()) {
        case .failure(let error):
            let code: AppErrorCode = error == .expired ? .invitationExpired : .invalidInvitation
            throw SessionServiceError(code, detail: "invitation parse failed")
        case .success(let value):
            let hostId = value.hostHint ?? LaunchOptions.fixtureInvitationHostId
            guard FixtureCatalog.hosts.contains(where: { $0.hostId == hostId }) else {
                throw SessionServiceError(.invalidInvitation, detail: "unknown host")
            }
            let prompt = PairingPrompt(
                hostId: hostId,
                accessURL: value.accessURL,
                fingerprint: FixtureCatalog.fingerprint,
                fingerprintDisplay: FixtureCatalog.fingerprintDisplay,
                displayName: "Studio Mac",
                osFamily: "macOS",
                expiresAt: clock.now().addingTimeInterval(120)
            )
            pendingPrompt = prompt
            pendingInvitation = invitation
            return prompt
        }
    }

    func pairingDecide(approved: Bool, expectedFingerprint: String?) async throws {
        guard let prompt = pendingPrompt else {
            throw SessionServiceError(.invalidInvitation, detail: "no pending prompt")
        }
        if let expectedFingerprint, expectedFingerprint != prompt.fingerprint {
            throw SessionServiceError(.fingerprintMismatch)
        }
        if approved, clock.now() >= prompt.expiresAt {
            pendingPrompt = nil
            pendingInvitation = nil
            throw SessionServiceError(.invitationExpired)
        }
        if approved {
            paired = true
            // Core records the first authorized Host as the default on pairing.
            defaultHostId = prompt.hostId
            pendingPrompt = nil
            pendingInvitation = nil
        } else {
            paired = false
            pendingPrompt = nil
            pendingInvitation = nil
        }
    }

    func pairingCancel() async {
        pendingPrompt = nil
        pendingInvitation = nil
    }

    // MARK: - Hosts and sessions

    func hosts() async throws -> [HostSummary] {
        try requirePaired()
        // A remote revocation reaches the shell as an authoritative Host read
        // failure. It is one-shot so the re-pair and forget routes still work.
        if options.revokedOnOpen, !revokedReported {
            revokedReported = true
            throw SessionServiceError(.revoked)
        }
        guard options.incompatibleProtocol || options.legacyProtocol else {
            return FixtureCatalog.hosts
        }
        let version = options.legacyProtocol ? "0" : "2"
        return FixtureCatalog.hosts.map { host in
            HostSummary(
                hostId: host.hostId,
                online: host.online,
                fingerprint: host.fingerprint,
                protocolVersion: version
            )
        }
    }

    func sessions(hostId: String) async throws -> [SessionSummary] {
        try requirePaired()
        guard let host = FixtureCatalog.hosts.first(where: { $0.hostId == hostId }) else {
            throw SessionServiceError(.unavailable, detail: "unknown host")
        }
        guard host.online else { throw SessionServiceError(.hostOffline) }
        return FixtureCatalog.sessions(hostId: hostId).map(withRunningState)
    }

    func cachedSessions(hostId: String) async throws -> [SessionSummary] {
        try requirePaired()
        return FixtureCatalog.sessions(hostId: hostId).map(withRunningState)
    }

    func capabilities(hostId: String, sessionId: String) async throws -> SessionCapabilities {
        try requirePaired()
        let readSupported = !options.queueUnsupported
        if sessionId == "s-legacy" {
            return SessionCapabilities(
                running: runningSessions.contains(sessionId),
                supportsSteer: false,
                supportsQueue: true,
                supportsQueueRead: readSupported,
                supportsQueueEdit: false,
                supportsQueueRemove: false,
                supportsQueuePromote: false
            )
        }
        return SessionCapabilities(
            running: runningSessions.contains(sessionId),
            supportsSteer: true,
            supportsQueue: true,
            supportsQueueRead: readSupported,
            supportsQueueEdit: readSupported,
            supportsQueueRemove: readSupported,
            supportsQueuePromote: readSupported
        )
    }

    /// Mirrors the Source-reported running state the fixture keeps in memory.
    private func withRunningState(_ session: SessionSummary) -> SessionSummary {
        var copy = session
        copy.running = runningSessions.contains(session.sessionId)
        return copy
    }

    // MARK: - Watch

    func startWatch(hostId: String, sessionId: String) async throws {
        try requirePaired()
        guard FixtureCatalog.sessions(hostId: hostId).contains(where: { $0.sessionId == sessionId }) else {
            throw SessionServiceError(.unavailable, detail: "unknown session")
        }
        let context = SessionContext(hostId: hostId, sessionId: sessionId)
        let sameWatch = activeWatch == context
        if !sameWatch {
            streamTask?.cancel()
            streamTask = nil
        } else if streamTask == nil, options.streamOnOpen {
            // A UI test can restart the same watch after the view was rebuilt.
            // Allow the deterministic scripted stream to run again instead of
            // leaving the transcript without its preview phase.
            didStream = false
        }
        activeWatch = context
        _ = try await historyPage(
            hostId: hostId, sessionId: sessionId, source: .online,
            continuation: nil,
            maxMessages: 50, maxBytes: 256 * 1024
        )
        startScriptedStreamIfNeeded(hostId: hostId, sessionId: sessionId)
        scheduleLifecycleEventsIfNeeded(hostId: hostId, sessionId: sessionId)
    }

    func stopWatch() {
        streamTask?.cancel()
        streamTask = nil
        settlementTasks.forEach { $0.cancel() }
        settlementTasks.removeAll()
        lifecycleTasks.forEach { $0.cancel() }
        lifecycleTasks.removeAll()
        activeWatch = nil
    }

    /// Deterministic one-shot lifecycle scenarios used by UI tests. They fire
    /// after the first watch's reset so the app has a loaded conversation.
    private func scheduleLifecycleEventsIfNeeded(hostId: String, sessionId: String) {
        guard !didEmitLifecycleEvents else { return }
        didEmitLifecycleEvents = true
        if options.revokedOnOpen {
            let task = Task { [weak self] in
                guard let self else { return }
                await self.clock.sleep(for: .milliseconds(180))
                guard !Task.isCancelled else { return }
                self.revoked = true
            }
            lifecycleTasks.append(task)
        } else if options.watchEndedOnOpen {
            let task = Task { [weak self] in
                guard let self else { return }
                await self.clock.sleep(for: .milliseconds(180))
                guard !Task.isCancelled else { return }
                self.activeWatch = nil
            }
            lifecycleTasks.append(task)
        } else if options.offlineOnOpen {
            let task = Task { [weak self] in
                guard let self else { return }
                await self.clock.sleep(for: .milliseconds(180))
                guard !Task.isCancelled else { return }
                self.publishHostConnection(hostId: hostId, state: "offline")
            }
            lifecycleTasks.append(task)
        }
    }

    private func startScriptedStreamIfNeeded(hostId: String, sessionId: String) {
        guard options.streamOnOpen, !didStream else { return }
        didStream = true
        runningSessions.insert(sessionId)
        streamTask = Task { [weak self] in
            guard let self else { return }
            for _ in 1...8 {
                await self.clock.sleep(for: .milliseconds(1_200))
                if Task.isCancelled { return }
            }
            let finalMessage = ConversationMessage(
                messageId: "msg-live-0001",
                role: .assistant,
                blocks: [
                    ConversationBlock(
                        blockId: "msg-live-0001-block-0",
                        kind: .text,
                        text: "Streaming completed. All **8** synthetic chunks were applied."
                    )
                ],
                createdAtUnixMs: Int64(self.clock.now().timeIntervalSince1970 * 1000),
                deliveryId: nil
            )
            self.appendMessage(finalMessage, hostId: hostId, sessionId: sessionId)
            self.runningSessions.remove(sessionId)
        }
    }

    // MARK: - Commands

    func send(hostId: String, sessionId: String, text: String, delivery: DeliveryChoice) async throws -> CommandReceipt {
        try requirePaired()
        guard activeWatch == SessionContext(hostId: hostId, sessionId: sessionId) else {
            throw SessionServiceError(.unavailable, detail: "watch not active")
        }
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw SessionServiceError(.invalidInvitation, detail: "empty message")
        }
        await delayViewportTransition()
        try Task.checkCancellation()
        let capabilities = try await capabilities(hostId: hostId, sessionId: sessionId)
        if capabilities.running {
            switch delivery {
            case .send:
                throw SessionServiceError(.unsupportedDelivery)
            case .steer where !capabilities.supportsSteer:
                throw SessionServiceError(.unsupportedDelivery)
            case .queue where !capabilities.supportsQueue:
                throw SessionServiceError(.unsupportedDelivery)
            case .steer, .queue:
                break
            }
        } else {
            // The native queue is the ordinary Send default, including while
            // idle; start-if-idle and steer remain explicit alternatives.
            switch delivery {
            case .steer where !capabilities.supportsSteer:
                throw SessionServiceError(.unsupportedDelivery)
            case .queue where !capabilities.supportsQueue:
                throw SessionServiceError(.unsupportedDelivery)
            case .send, .steer, .queue:
                break
            }
        }

        commandCounter += 1
        let receiptId = String(format: "cmd-%04d", commandCounter)
        if options.sendRejected {
            return CommandReceipt(
                commandId: receiptId, requestId: "req-\(receiptId)", status: .rejected, delivery: delivery
            )
        }
        let uncertain = options.sendUncertain && !didReturnUncertain
        if uncertain { didReturnUncertain = true }
        if !capabilities.running {
            runningSessions.insert(sessionId)
        }
        let echoMessageId = options.sendEcho ? "msg-echo-\(receiptId)" : nil
        let receipt = CommandReceipt(
            commandId: receiptId,
            requestId: "req-\(receiptId)",
            status: uncertain ? .uncertain : .accepted,
            delivery: delivery,
            messageId: echoMessageId,
            deliveryId: options.sendEcho ? "del-\(receiptId)" : nil
        )
        operationJournal.recordSend(
            receipt: receipt,
            hostId: hostId,
            sessionId: sessionId,
            instanceId: instanceId
        )
        if uncertain {
            scheduleSettlement(receipt: receipt, hostId: hostId, sessionId: sessionId)
        }
        if let echoMessageId {
            scheduleEcho(
                messageId: echoMessageId,
                text: text,
                hostId: hostId,
                sessionId: sessionId
            )
        }
        return receipt
    }

    // MARK: - Pending queue

    func pendingQueue(hostId: String, sessionId: String) async throws -> QueueSnapshot {
        try requirePaired()
        if options.queueUnsupported {
            throw SessionServiceError(.unsupportedCapability, detail: "queue read unsupported")
        }
        if queueReadFails {
            throw SessionServiceError(.unavailable, detail: "queue read failed")
        }
        if let existing = queueBySession[sessionId] {
            return existing
        }
        let created = QueueSnapshot(
            available: true,
            running: runningSessions.contains(sessionId),
            items: options.queueOnOpen ? Self.fixtureQueueItems() : []
        )
        queueBySession[sessionId] = created
        return created
    }

    func updateQueueItem(
        hostId: String,
        sessionId: String,
        itemId: String,
        action: QueueAction,
        text: String
    ) async throws -> QueueMutation {
        try requirePaired()
        guard var snapshot = queueBySession[sessionId] else {
            throw SessionServiceError(.unavailable, detail: "queue not read")
        }
        guard let index = snapshot.items.firstIndex(where: { $0.itemID == itemId }) else {
            // The item was consumed between the menu and the action.
            throw SessionServiceError(.conflict, detail: "queue item consumed")
        }
        guard snapshot.items[index].advertises(action) else {
            throw SessionServiceError(.conflict, detail: "queue action not advertised")
        }
        queueMutations.append((itemID: itemId, action: action, text: text))
        var items = snapshot.items
        switch action {
        case .edit:
            let original = items[index]
            items[index] = QueueItem(
                itemID: original.itemID,
                placement: original.placement,
                deliveryID: original.deliveryID,
                blocks: [.text(text)],
                actions: original.actions
            )
        case .remove:
            items.remove(at: index)
        case .promote:
            let original = items[index]
            items[index] = QueueItem(
                itemID: original.itemID,
                placement: "steering",
                deliveryID: original.deliveryID,
                blocks: original.blocks,
                actions: original.actions
            )
        }
        snapshot = QueueSnapshot(
            available: true,
            running: snapshot.running,
            items: items
        )
        queueBySession[sessionId] = snapshot
        commandCounter += 1
        let receipt = CommandReceipt(
            commandId: String(format: "cmd-queue-%04d", commandCounter),
            requestId: String(format: "req-queue-%04d", commandCounter),
            status: .confirmed,
            delivery: nil
        )
        if options.queueMutationRefreshFails {
            queueReadFails = true
        }
        return QueueMutation(
            itemID: itemId,
            action: action,
            operation: OperationReceipt(
                operationId: receipt.commandId,
                kind: .control,
                scope: OperationScope(
                    instanceId: instanceId,
                    hostId: hostId,
                    sessionId: sessionId
                ),
                status: .confirmed,
                receipt: receipt,
                reply: nil,
                content: nil,
                readError: nil
            )
        )
    }

    private static func fixtureQueueItems() -> [QueueItem] {
        [
            QueueItem(
                itemID: "queue-1",
                placement: "queued",
                deliveryID: "delivery-1",
                blocks: [.text("first queued instruction")],
                actions: [.edit, .remove]
            ),
            QueueItem(
                itemID: "queue-2",
                placement: "queued",
                deliveryID: "delivery-2",
                blocks: [
                    .text("second queued instruction"),
                    .attachment(
                        mediaType: "image/png",
                        name: "screenshot.png",
                        size: 42,
                        available: true
                    ),
                ],
                actions: [.edit, .remove, .promote]
            ),
        ]
    }

    func stop(hostId: String, sessionId: String) async throws -> CommandReceipt {
        try requirePaired()
        guard activeWatch == SessionContext(hostId: hostId, sessionId: sessionId) else {
            throw SessionServiceError(.unavailable, detail: "watch not active")
        }
        guard runningSessions.contains(sessionId) else {
            throw SessionServiceError(.conflict, detail: "not running")
        }
        commandCounter += 1
        let receipt = CommandReceipt(
            commandId: String(format: "cmd-%04d", commandCounter),
            requestId: String(format: "req-cmd-%04d", commandCounter),
            status: .uncertain,
            delivery: nil
        )
        operationJournal.recordControl(
            receipt: receipt,
            hostId: hostId,
            sessionId: sessionId,
            instanceId: instanceId
        )
        let stopReceipt = receipt
        let task = Task { [weak self] in
            guard let self else { return }
            await self.clock.sleep(for: .milliseconds(320))
            if Task.isCancelled { return }
            self.runningSessions.remove(sessionId)
            var settled = stopReceipt
            settled.status = .confirmed
            self.operationJournal.settle(commandId: settled.commandId, status: .confirmed)
        }
        settlementTasks.append(task)
        return receipt
    }

    private func scheduleSettlement(receipt: CommandReceipt, hostId: String, sessionId: String) {
        // UI tests need a visible uncertain window before the Host settles.
        let delay = options.sendUncertain ? 4_000 : 320
        let task = Task { [weak self] in
            guard let self else { return }
            await self.clock.sleep(for: .milliseconds(delay))
            if Task.isCancelled { return }
            var settled = receipt
            settled.status = .confirmed
            self.operationJournal.settle(commandId: settled.commandId, status: .confirmed)
        }
        settlementTasks.append(task)
    }

    /// Simulates a Core that commits the user message and echoes it back with
    /// its own message id.
    private func scheduleEcho(
        messageId: String,
        text: String,
        hostId: String,
        sessionId: String
    ) {
        let task = Task { [weak self] in
            guard let self else { return }
            await self.clock.sleep(for: .milliseconds(120))
            guard !Task.isCancelled else { return }
            let message = ConversationMessage(
                messageId: messageId,
                role: .user,
                blocks: [
                    ConversationBlock(
                        blockId: "\(messageId)-block-0",
                        kind: .text,
                        text: text
                    )
                ],
                createdAtUnixMs: Int64(self.clock.now().timeIntervalSince1970 * 1000),
                deliveryId: nil
            )
            self.appendMessage(message, hostId: hostId, sessionId: sessionId)
        }
        settlementTasks.append(task)
    }

    // MARK: - Questions

    func listQuestions(hostId: String, sessionId: String, cursor: String) async throws -> QuestionPage {
        try requirePaired()
        let batches = questionBatches(sessionId: sessionId)
        return QuestionPage(
            batches: batches,
            nextCursor: "",
            stamp: questionStamp(sessionId: sessionId),
            complete: true
        )
    }

    func question(hostId: String, sessionId: String, batchId: String) async throws -> QuestionBatch {
        try requirePaired()
        guard let batch = questionBatches(sessionId: sessionId)
            .first(where: { $0.batchID == batchId }) else {
            throw SessionServiceError(.unavailable, detail: "question not found")
        }
        return batch
    }

    func answerQuestion(
        hostId: String,
        sessionId: String,
        batch: QuestionBatch,
        answers: [QuestionAnswer]
    ) async throws -> CommandReceipt {
        try requirePaired()
        guard activeWatch == SessionContext(hostId: hostId, sessionId: sessionId) else {
            throw SessionServiceError(.unavailable, detail: "watch not active")
        }
        guard let current = questionBatches(sessionId: sessionId)
            .first(where: { $0.batchID == batch.batchID }) else {
            throw SessionServiceError(.conflict, detail: "question is no longer pending")
        }
        guard current.guardValue == batch.guardValue else {
            throw SessionServiceError(.conflict, detail: "question guard changed")
        }
        guard batch.canAnswer else {
            throw SessionServiceError(.conflict, detail: "question phase is not answerable")
        }
        let questionIds = Set(batch.questions.map(\.id))
        guard !answers.isEmpty,
              answers.allSatisfy({ questionIds.contains($0.id) }) else {
            throw SessionServiceError(.invalidInvitation, detail: "unknown question id")
        }
        await delayViewportTransition()
        try Task.checkCancellation()
        if options.delayQuestionRemoval {
            let task = Task { [weak self] in
                guard let self else { return }
                // Long enough for a UI test to observe the read-only submitted
                // card before the Host observation removes the batch.
                await self.clock.sleep(for: .milliseconds(10_000))
                guard !Task.isCancelled else { return }
                self.questionBatchesBySession[sessionId] = []
                self.questionRevisionBySession[sessionId] =
                    (self.questionRevisionBySession[sessionId] ?? 1) + 1
            }
            lifecycleTasks.append(task)
        } else {
            questionBatchesBySession[sessionId] = []
            questionRevisionBySession[sessionId] = (questionRevisionBySession[sessionId] ?? 1) + 1
        }
        commandCounter += 1
        let receipt = CommandReceipt(
            commandId: String(format: "cmd-answer-%04d", commandCounter),
            requestId: String(format: "req-answer-%04d", commandCounter),
            status: .accepted,
            delivery: nil
        )
        openQuestionCommands.insert(receipt.commandId)
        let receiptID = receipt.commandId
        let task = Task { [weak self] in
            guard let self else { return }
            await self.clock.sleep(for: .milliseconds(320))
            guard !Task.isCancelled else { return }
            self.openQuestionCommands.remove(receiptID)
        }
        settlementTasks.append(task)
        return receipt
    }

    func cancelQuestionAnswer(
        hostId: String,
        sessionId: String,
        commandId: String
    ) async throws -> Bool {
        try requirePaired()
        return openQuestionCommands.remove(commandId) != nil
    }

    func requestQuestionAnswerCancel(
        hostId: String,
        sessionId: String,
        commandId: String
    ) async throws -> QuestionCancelReceipt {
        let requested = try await cancelQuestionAnswer(
            hostId: hostId,
            sessionId: sessionId,
            commandId: commandId
        )
        return QuestionCancelReceipt(commandID: commandId, cancellationRequested: requested)
    }

    // MARK: - Approvals

    func approvals(hostId: String, sessionId: String) async throws -> [Approval] {
        try requirePaired()
        return [approval(for: hostId, sessionId: sessionId)]
    }

    func approval(hostId: String, approvalId: String) async throws -> Approval {
        try requirePaired()
        let current = approval(for: hostId, sessionId: "s-001")
        guard current.approvalId == approvalId else {
            throw SessionServiceError(.unavailable, detail: "approval not found")
        }
        return current
    }

    func resolveApproval(
        hostId: String,
        sessionId: String,
        approvalId: String,
        version: Int,
        digestHex: String,
        allow: Bool
    ) async throws -> Approval {
        try requirePaired()
        var current = approval(for: hostId, sessionId: sessionId)
        guard current.approvalId == approvalId, current.sessionId == sessionId else {
            throw SessionServiceError(.conflict, detail: "approval not found")
        }
        guard current.state == .pending else {
            throw SessionServiceError(.conflict, detail: "approval is not pending")
        }
        // `fastClock` simulates a device clock ahead of the Host: the fixture
        // Host still considers the request valid, so it accepts the decision
        // even though the app's local clock is past the absolute expiry.
        if options.approvalVariant != .fastClock {
            guard clock.now().timeIntervalSince1970 * 1000 < Double(current.expiresAtUnixMs) else {
                current.state = .expired
                approvalsBySession[sessionId] = current
                throw SessionServiceError(.conflict, detail: "approval expired")
            }
        }
        guard current.version == version, current.digestHex == digestHex else {
            current.state = .changed
            approvalsBySession[sessionId] = current
            throw SessionServiceError(.staleApproval, detail: "reviewed variant is stale")
        }
        if options.approvalVariant == .changed, !didSimulateApprovalChange {
            didSimulateApprovalChange = true
            current = Approval(
                approvalId: current.approvalId,
                sessionId: current.sessionId,
                toolName: current.toolName,
                callId: current.callId,
                reason: current.reason + " (updated command)",
                version: current.version + 1,
                expiresAtUnixMs: current.expiresAtUnixMs,
                digestHex: "b7e2c4a6d8f01e3c5a7b9d1f3e5c7a9b1d3f5e7c9a1b3d5f7e9c1a3b5d7f9e1c",
                state: .pending,
                review: ApprovalReviewDetails(
                    action: "Run the updated release verification script",
                    target: "tools/release/verify-v2.sh",
                    impact: "Executes the updated checks and replaces the previous report.",
                    availability: .complete
                )
            )
            approvalsBySession[sessionId] = current
            throw SessionServiceError(.staleApproval, detail: "approval changed elsewhere")
        }
        current.state = allow ? .allowed : .rejected
        approvalsBySession[sessionId] = current
        return current
    }

    // MARK: - Drafts

    func saveDraft(hostId: String, sessionId: String, text: String) async throws {
        try draftStore.save(text, hostId: hostId, sessionId: sessionId)
    }

    func loadDraft(hostId: String, sessionId: String) async throws -> String? {
        try draftStore.load(hostId: hostId, sessionId: sessionId)
    }

    func clearDraft(hostId: String, sessionId: String) async throws {
        try draftStore.clear(hostId: hostId, sessionId: sessionId)
    }

    // MARK: - Diagnostics

    func diagnosticsCapture(refresh: Bool) async throws -> DiagnosticsCapture {
        try requirePaired()
        if options.diagnosticsFailure {
            throw SessionServiceError(.unavailable)
        }
        return FixtureCatalog.diagnostics(now: clock.now())
    }

    func clearDiagnostics() async throws {
        // The fixture has no Core journal to clear.
    }

    // MARK: - Device lifecycle

    func forgetDevice() async throws {
        paired = false
        revoked = false
        pendingPrompt = nil
        pendingInvitation = nil
        stopWatch()
        operationJournal.reset()
        runningSessions.removeAll()
        approvalsBySession.removeAll()
        messagesBySession.removeAll()
        for host in FixtureCatalog.hosts {
            for session in FixtureCatalog.sessions(hostId: host.hostId) {
                try? draftStore.clear(hostId: host.hostId, sessionId: session.sessionId)
            }
        }
    }

    func revoke() async throws {
        stopWatch()
        paired = false
        revoked = true
        pendingPrompt = nil
        pendingInvitation = nil
        operationJournal.reset()
        runningSessions.removeAll()
        approvalsBySession.removeAll()
        messagesBySession.removeAll()
        for host in FixtureCatalog.hosts {
            for session in FixtureCatalog.sessions(hostId: host.hostId) {
                try? draftStore.clear(hostId: host.hostId, sessionId: session.sessionId)
            }
        }
    }

    // MARK: - Test helpers

    private func questionBatches(sessionId: String) -> [QuestionBatch] {
        if let cached = questionBatchesBySession[sessionId] {
            return cached
        }
        guard options.questionsOnOpen,
              questionInitializedSessions.insert(sessionId).inserted else {
            return []
        }
        let batch = FixtureCatalog.questionBatch(
            sessionId: sessionId, compact: options.delaysViewportTransitions
        )
        questionBatchesBySession[sessionId] = [batch]
        questionRevisionBySession[sessionId] = 1
        return [batch]
    }

    private func questionStamp(sessionId: String) -> QuestionStamp {
        QuestionStamp(
            observationEpoch: "fixture-questions-\(sessionId)",
            revision: questionRevisionBySession[sessionId] ?? 1
        )
    }

    // MARK: - Internal

    func requirePaired() throws {
        if revoked { throw SessionServiceError(.revoked) }
        guard paired else { throw SessionServiceError(.notPaired) }
    }

    func delayViewportTransition(for duration: Duration = .seconds(4)) async {
        if options.delaysViewportTransitions {
            await clock.sleep(for: duration)
        }
    }

    func messages(for hostId: String, sessionId: String) -> [ConversationMessage] {
        if let cached = messagesBySession[sessionId] { return cached }
        let generated = FixtureCatalog.conversation(sessionId: sessionId, hostId: hostId, now: clock.now())
        messagesBySession[sessionId] = generated
        return generated
    }

    private func appendMessage(_ message: ConversationMessage, hostId: String, sessionId: String) {
        var current = messages(for: hostId, sessionId: sessionId)
        current.append(message)
        messagesBySession[sessionId] = current
    }

    private func approval(for hostId: String, sessionId: String) -> Approval {
        if var cached = approvalsBySession[sessionId] {
            // The fixture Host enforces its own short TTL. `fastClock` is
            // intentionally exempt so the Host keeps reporting it pending.
            if options.approvalVariant == .shortLived,
               cached.state == .pending,
               clock.now().timeIntervalSince1970 * 1000 >= Double(cached.expiresAtUnixMs) {
                cached.state = .expired
                approvalsBySession[sessionId] = cached
            }
            return cached
        }
        let created = FixtureCatalog.approval(
            sessionId: sessionId,
            now: clock.now(),
            variant: options.approvalVariant
        )
        approvalsBySession[sessionId] = created
        return created
    }

}

// MARK: - Shared-controller fixture bridge

extension FixtureSessionService: SessionInventoryFallback {}

extension FixtureSessionService: AppStateProviding {
    public func appStateBridge(hostId: String, sessionId: String) -> AppStateBridge? {
        // Every fixture scenario is driven by the shared controller; the
        // deterministic JSON is the fixture's authoritative Host snapshot.
        //
        // The shell asks for a host-agnostic controller (`""`/`""`). A fixture
        // service is exactly one deterministic profile, so resolve that request
        // to its default Host while keeping the empty session: the result is a
        // host-scoped controller for the app-level monitor and switcher, and
        // each conversation still owns its own session-scoped controller.
        // Seeding the synthetic empty Host instead would drop every projected
        // Host connection row, leaving the chrome at "Connecting" and disabling
        // every Host-gated action (send, approvals, question answers).
        let resolvedHost = hostId.isEmpty
            ? (defaultHostId ?? FixtureCatalog.hosts.first?.hostId ?? "studio-mac")
            : hostId
        let key = "\(resolvedHost)/\(sessionId)"
        if let cached = bridgeCache[key] { return cached }
        guard let data = fixtureBridgeJSON(hostId: resolvedHost, sessionId: sessionId),
              let json = String(data: data, encoding: .utf8),
              let bridge = try? AppStateBridge.fixture(json) else { return nil }
        bridgeCache[key] = bridge
        return bridge
    }
}

extension FixtureSessionService {
    func fixtureBridgeJSON(hostId: String, sessionId: String) -> Data? {
        var sessions: [[String: Any]] = FixtureCatalog.sessions(hostId: hostId).map { row in
            [
                "session_id": row.sessionId,
                "title": row.title,
                "cwd": row.cwd,
                "created_at_unix_ms": row.createdAtUnixMs,
                "updated_at_unix_ms": row.updatedAtUnixMs,
                "running": runningSessions.contains(row.sessionId),
                "agent_available": row.agentAvailable,
                "blank": row.blank,
                "parent_session_id": "",
                "origin": "native",
                "history_cursor": "",
                "source_capabilities": NSNull(),
                "queued_prompts": 0,
                "archived": row.archived,
                "instance_id": row.instanceId,
            ]
        }
        if !sessions.contains(where: { ($0["session_id"] as? String) == sessionId }) {
            sessions.append([
                "session_id": sessionId,
                "title": sessionId,
                "cwd": "/work/whalerein",
                "created_at_unix_ms": 0,
                "updated_at_unix_ms": 0,
                "running": runningSessions.contains(sessionId),
                "agent_available": true,
                "blank": false,
                "parent_session_id": "",
                "origin": "native",
                "history_cursor": "",
                "source_capabilities": NSNull(),
                "queued_prompts": 0,
                "archived": false,
                "instance_id": "",
            ])
        }

        let conversation = options.shortHistoryWithRetry
            ? [[
                "id": "short-3",
                "role": "assistant",
                "text": "Short history 3",
                "at": 1_761_000_000_000,
            ] as [String: Any]]
            : (messagesBySession[sessionId]
                ?? FixtureCatalog.conversation(sessionId: sessionId, hostId: hostId))
            .suffix(options.streamOnOpen ? 1 : Int.max)
            .enumerated()
            .map { index, message in
                var value: [String: Any] = [
                    "id": message.messageId,
                    "role": roleName(message.role),
                    "text": message.plainText,
                    "at": message.createdAtUnixMs + Int64(index),
                ]
                if message.role == .tool {
                    value["tool"] = [
                        "name": "bash",
                        "summary": message.plainText,
                        "state": "succeeded",
                    ]
                }
                return value
            }

        let queue: [[String: Any]] = options.queueOnOpen
            ? Self.fixtureQueueItems().map { item in
                [
                    "id": item.itemID,
                    "text": item.textContent,
                    "placement": item.placement,
                    "actions": item.actions.map(\.rawValue),
                ] as [String: Any]
            }
            : []
        var root: [String: Any] = [
            "host_id": hostId,
            "host_display_name": hostId,
            "active_session": sessionId,
            "sessions": sessions,
            "conversation": conversation,
            "queue": queue,
            "running": runningSessions.contains(sessionId),
            "now_unix_ms": Int(Date().timeIntervalSince1970 * 1000),
            "echo_user": options.sendEcho,
            "reply_text": options.replyWithoutUserEcho ? "Completed fixture reply" : NSNull(),
            "stream_text": options.replyWithoutUserEcho ? "Streaming fixture reply" : NSNull(),
            "send_uncertain": options.sendUncertain,
            "send_rejected": options.sendRejected,
            "short_history": options.shortHistoryWithRetry,
            "approval_changed_once": options.approvalVariant == .changed,
            "delay_question_removal": options.delayQuestionRemoval,
            "stream_on_open": options.streamOnOpen,
            "watch_ended_on_open": options.watchEndedOnOpen,
            "run_after_send": options.runAfterSend,
            "paged_history": options.delaysViewportTransitions,
        ]
        if let approval = approvalsBySession[sessionId]
            ?? FixtureCatalog.approval(sessionId: sessionId, variant: options.approvalVariant).self as Approval? {
            root["approval"] = approvalJSON(approval)
        }
        if options.questionsOnOpen, !options.delaysViewportTransitions {
            let batches = questionBatchesBySession[sessionId]
                ?? [FixtureCatalog.questionBatch(sessionId: sessionId)]
            if let batch = batches.first {
                root["question"] = questionJSON(batch)
            }
        }
        // The shared controller's Host monitor starts from this document. An
        // offline-on-open scenario therefore seeds the offline state here; the
        // fixture's own event stream still publishes its legacy transition.
        if let connection = hostConnection(hostId: hostId) {
            root["host_connection_state"] =
                options.offlineOnOpen ? "offline" : connection.state
            root["host_connection_code"] = connection.code
        }
        return try? JSONSerialization.data(withJSONObject: root)
    }

    private func roleName(_ role: MessageRole) -> String {
        switch role {
        case .user: return "user"
        case .assistant: return "assistant"
        case .tool: return "tool"
        case .notice: return "notice"
        case .system: return "context"
        case .unknown: return "unknown"
        }
    }

    private func approvalJSON(_ approval: Approval) -> [String: Any] {
        [
            "approval_id": approval.approvalId,
            "session_id": approval.sessionId,
            "tool_name": approval.toolName,
            "call_id": approval.callId,
            "reason": approval.reason,
            "digest": approval.digestHex,
            "version": approval.version,
            "expires_at_unix_ms": approval.expiresAtUnixMs,
            "state": approvalStateName(approval.state),
            "decision": "",
            "instance_id": "",
            "review_action": approval.review?.action ?? "",
            "review_target": approval.review?.target ?? "",
            "review_impact": approval.review?.impact ?? "",
            "review_availability": approval.review?.availability.rawValue ?? "unavailable",
        ]
    }

    private func approvalStateName(_ state: ApprovalState) -> String {
        // App-state compares the canonical Host enum string before a decision.
        switch state {
        case .pending: return "APPROVAL_STATE_PENDING"
        case .allowed: return "APPROVAL_STATE_ALLOWED"
        case .rejected: return "APPROVAL_STATE_REJECTED"
        case .expired: return "APPROVAL_STATE_EXPIRED"
        case .changed: return "APPROVAL_STATE_CHANGED"
        case .unavailable: return "APPROVAL_STATE_UNAVAILABLE"
        case .resolvedElsewhere: return "APPROVAL_STATE_RESOLVED_ELSEWHERE"
        case .unknown: return "APPROVAL_STATE_UNSPECIFIED"
        }
    }

    private func questionJSON(_ batch: QuestionBatch) -> [String: Any] {
        [
            "session_id": batch.sessionId,
            "batch_id": batch.batchId,
            "source_epoch": batch.sourceEpoch,
            "version": batch.version,
            "digest": batch.digestHex,
            "phase": batch.phase,
            "questions": batch.questions.map { question in
                [
                    "id": question.id,
                    "question": question.question,
                    "detail": question.detail ?? NSNull(),
                    "header": question.header ?? NSNull(),
                    "options": question.options.map { option in
                        [
                            "label": option.label,
                            "description": option.description ?? NSNull(),
                        ] as [String: Any]
                    },
                    "multi_select": question.multiSelect,
                    "intent": NSNull(),
                ] as [String: Any]
            },
            "answerable": batch.answerable,
            "content_unavailable": batch.contentUnavailable,
        ]
    }
}
