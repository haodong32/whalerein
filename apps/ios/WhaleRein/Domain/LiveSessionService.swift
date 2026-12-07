// Live SessionService over the Rust Core UniFFI binding.
//
// Blocking Core calls run off the main thread. A single background pump
// drains Core events so all presentation models receive domain envelopes
// in the same per-service sequence.
//
// Nothing here logs secrets, invitation URIs, message text or tool parameters.

import Foundation
import WhaleReinMobile

@MainActor
final class LiveSessionService: SessionService {
    private let coreHandle: CoreHandle
    private var core: MobileCore { coreHandle.core }
    let instanceId: String
    let appVersion: String

    private var eventPump: Task<Void, Never>?
    private var continuations: [UUID: AsyncStream<SessionEventEnvelope>.Continuation] = [:]

    private var activeWatch: SessionContext?
    private var activeGeneration: UInt64?
    private var watchRequest: UInt64 = 0
    private var watchTransition: Task<Void, Error>?
    private var sequence = 0
    private var lastPairingOutcome: PairingOutcome?
    private var pairingWaiters: [UUID: CheckedContinuation<PairingOutcome, Error>] = [:]

    var coreRevision: String { WhaleReinMobile.coreRevision() }

    // Core startup and shutdown can wait for default-QoS Rust threads.
    private nonisolated static let coreQueue = DispatchQueue(
        label: "com.whalerein.ios.core-lifecycle",
        qos: .default
    )

    private nonisolated static let callQueue = DispatchQueue(
        label: "com.whalerein.ios.core-calls",
        qos: .userInitiated,
        attributes: .concurrent
    )
    private nonisolated static let eventQueue = DispatchQueue(
        label: "com.whalerein.ios.core-events",
        qos: .utility
    )

    private final class CoreHandle: @unchecked Sendable {
        // The owning retain is released on the lifecycle queue because the
        // final UniFFI release can join the Rust runtime thread.
        private let reference: Unmanaged<MobileCore>
        var core: MobileCore { reference.takeUnretainedValue() }

        init(_ core: MobileCore) {
            reference = .passRetained(core)
        }

        deinit {
            let reference = self.reference
            LiveSessionService.coreQueue.async { reference.release() }
        }
    }

    // MARK: - Construction

    /// Opens the materialized config off the main actor, then installs the
    /// service and its event pump on the main actor.
    static func open(
        configPath: URL,
        appVersion: String,
        instanceId: String,
        diagnosticSink: (any CoreDiagnosticSink)? = nil,
        secretStore: @escaping @Sendable () throws -> any SecretStore
    ) async throws -> LiveSessionService {
        do {
            let handle: CoreHandle = try await withCheckedThrowingContinuation { continuation in
                coreQueue.async {
                    continuation.resume(with: Result {
                        let store = try secretStore()
                        if let diagnosticSink {
                            return try CoreHandle(MobileCore.newWithDiagnosticSink(
                                configPath: configPath.path,
                                secretStore: store,
                                appVersion: appVersion,
                                sink: diagnosticSink
                            ))
                        }
                        return try CoreHandle(MobileCore(
                            configPath: configPath.path,
                            secretStore: store,
                            appVersion: appVersion
                        ))
                    })
                }
            }
            return LiveSessionService(coreHandle: handle, appVersion: appVersion, instanceId: instanceId)
        } catch let error as MobileError {
            throw SessionServiceError(Self.map(error: error))
        }
    }

    private init(coreHandle: CoreHandle, appVersion: String, instanceId: String) {
        self.coreHandle = coreHandle
        self.instanceId = instanceId
        self.appVersion = appVersion
        self.eventPump = startEventPump()
    }

    deinit {
        eventPump?.cancel()
        for continuation in continuations.values {
            continuation.finish()
        }
        for waiter in pairingWaiters.values {
            waiter.resume(throwing: CancellationError())
        }
    }

    // MARK: - Event stream

    func makeEventStream() -> AsyncStream<SessionEventEnvelope> {
        let id = UUID()
        let (stream, continuation) = AsyncStream.makeStream(of: SessionEventEnvelope.self)
        continuations[id] = continuation
        continuation.onTermination = { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.continuations[id] = nil
            }
        }
        return stream
    }

    private func startEventPump() -> Task<Void, Never> {
        let handle = coreHandle
        return Task(priority: .utility) { [weak self] in
            while !Task.isCancelled {
                let events = await withCheckedContinuation { continuation in
                    Self.eventQueue.async {
                        continuation.resume(returning: handle.core.pollEvents(timeoutMs: 500))
                    }
                }
                guard !Task.isCancelled, let self else { return }
                if !events.isEmpty { await self.ingest(events) }
            }
        }
    }

    private func ingest(_ events: [ConversationEventEnvelope]) async {
        // Independent events can be handled even while a watch start is
        // returning the generation of its already-produced first baseline.
        for envelope in events where envelope.scope == nil {
            apply(envelope.event, watchScope: nil)
        }
        while let transition = watchTransition {
            _ = try? await transition.value
        }
        for envelope in events {
            guard let scope = envelope.scope else { continue }
            apply(envelope.event, watchScope: scope)
        }
    }

    private func apply(_ event: ConversationEvent, watchScope: WatchEventScope?) {
        switch event {
        case .pairingFinished(let hostId, let code):
            let outcome = PairingOutcome(hostId: hostId, code: code)
            deliverPairingOutcome(outcome)
            return
        case .pairingPrompt:
            return
        case .hostConnection(let hostId, let state, let code, let sinceUnixMs):
            // Host-scoped and independent of any watch. Broadcast it before the
            // watch guard so it is delivered with no session open and is never
            // dropped when a watch is replaced.
            broadcastHostConnection(
                hostId: hostId,
                state: state,
                code: code,
                sinceUnixMs: sinceUnixMs
            )
            return
        case .commandStatus(let session, let command):
            broadcast(
                .commandStatus(Self.map(command: command, delivery: nil)),
                scope: SessionContext(hostId: session.hostId, sessionId: session.sessionId)
            )
            return
        case .watchEnded:
            // The consumer stops the watch before Core emits this event, so it
            // must be delivered without the active-watch guard. Its scope still
            // names the watch that ended.
            if let watchScope {
                broadcast(
                    .watchEnded(reason: "ended"),
                    scope: SessionContext(
                        hostId: watchScope.hostId,
                        sessionId: watchScope.sessionId
                    ),
                    watchScope: watchScope
                )
            }
            return
        default:
            break
        }

        guard let watchScope,
              watchScope.generation == activeGeneration,
              let scope = activeWatch,
              scope.hostId == watchScope.hostId, scope.sessionId == watchScope.sessionId else { return }

        func emit(_ event: MessageEvent) {
            broadcast(event, scope: scope, watchScope: watchScope)
        }

        switch event {
        case .state(_, _, let running, _, let approvals):
            emit(.approvals(approvals.map(Self.map(approval:))))
            emit(.runtimeChanged(running: running))

        case .historySnapshot(let page, let continuity):
            emit(.historySnapshot(Self.map(historyPage: page), replacing: continuity == .replacement))

        case .historyUnavailable(let code):
            emit(.historyUnavailable(Self.map(code: code)))

        case .historyReset:
            break

        case .message(let message, _, _):
            emit(.message(Self.map(message: message)))

        case .preview(let attempt, _, let kind, let text, let replace, let incomplete):
            // Answer and reasoning previews keep distinct typed identities.
            switch kind {
            case "reasoning":
                emit(
                    .reasoningPreview(
                        attemptId: attempt.attemptId,
                        text: text,
                        replace: replace,
                        incomplete: incomplete
                    )
                )
            case "text":
                emit(
                    .preview(attemptId: attempt.attemptId, text: text, replace: replace, incomplete: incomplete)
                )
            default:
                break
            }

        case .toolActivity(let activity):
            emit(
                .toolActivity(Self.map(toolActivity: activity))
            )

        case .attemptEnded(let attempt, let outcome):
            emit(
                .attemptEnded(attemptId: attempt.attemptId, outcome: Self.map(outcome: outcome))
            )

        case .approvalChanged(let approval):
            let mapped = Self.map(approval: approval)
            emit(.approvalChanged(mapped))

        case .questions(let view):
            // Core owns reconciliation and freshness. The app never polls or
            // turns a missing/loading view into an empty collection.
            emit(.questions(Self.map(questions: view)))

        case .error(let code, _):
            emit(
                .error(code: Self.map(code: code), message: Self.staticMessage(for: Self.map(code: code)))
            )

        case .droppedEvents(let count):
            // The bounded Core queue discarded older events. Surface the loss
            // explicitly instead of silently treating the transcript as whole.
            emit(
                .error(
                    code: .internalError,
                    message: "The event stream dropped \(count) events and must be refreshed."
                )
            )

        case .watchEnded:
            emit(.watchEnded(reason: "ended"))

        case .pairingFinished, .pairingPrompt, .hostConnection, .commandStatus:
            break
        }
    }

    private func broadcast(_ event: MessageEvent, scope: SessionContext, watchScope: WatchEventScope? = nil) {
        sequence += 1
        let envelope = SessionEventEnvelope(
            hostId: scope.hostId,
            sessionId: scope.sessionId,
            sequence: sequence,
            event: event,
            watchGeneration: watchScope?.generation,
            observationID: watchScope?.observationId
        )
        for continuation in continuations.values {
            continuation.yield(envelope)
        }
    }

    /// Host-scoped events are not owned by a watch: they are delivered with an
    /// empty session id and survive every watch replacement.
    private func broadcastHostConnection(
        hostId: String,
        state: String,
        code: String?,
        sinceUnixMs: UInt64
    ) {
        sequence += 1
        let envelope = SessionEventEnvelope(
            hostId: hostId,
            sessionId: "",
            sequence: sequence,
            event: .hostConnection(
                hostId: hostId,
                state: state,
                code: code,
                sinceUnixMs: sinceUnixMs
            )
        )
        for continuation in continuations.values {
            continuation.yield(envelope)
        }
    }

    // MARK: - Host connection

    func hostConnection(hostId: String) -> HostConnectionSnapshot? {
        let core = self.core
        guard let view = core.hostConnection(hostId: hostId) else { return nil }
        return HostConnectionSnapshot(
            hostId: view.hostId,
            state: view.state,
            code: view.code,
            sinceUnixMs: view.sinceUnixMs
        )
    }

    func startHostMonitor(hostIds: [String]) {
        let core = self.core
        core.startHostMonitor(hostIds: hostIds)
    }

    func stopHostMonitor() {
        let core = self.core
        core.stopHostMonitor()
    }

    // MARK: - Pairing

    func pairingStart(invitation: String) async throws -> PairingPrompt {
        lastPairingOutcome = nil
        let view = try await call { core in try core.pairingStart(invitation: invitation) }
        guard let accessURL = URL(string: view.accessUrl) else {
            throw SessionServiceError(.invalidInvitation)
        }
        return PairingPrompt(
            hostId: view.hostId,
            accessURL: accessURL,
            fingerprint: view.fingerprint,
            fingerprintDisplay: view.fingerprintDisplay,
            displayName: view.displayName,
            osFamily: view.osFamily,
            expiresAt: Date().addingTimeInterval(120)
        )
    }

    func pairingDecide(approved: Bool, expectedFingerprint: String?) async throws {
        try await call { core in
            try core.pairingDecide(approved: approved, expectedFingerprint: expectedFingerprint)
        }
        guard approved else { return }
        let outcome = try await awaitPairingOutcome(timeout: .seconds(610))
        guard let hostId = outcome.hostId, !hostId.isEmpty else {
            throw SessionServiceError(Self.map(pairingCode: outcome.code))
        }
    }

    func pairingCancel() async {
        _ = try? await call { core in core.pairingCancel() }
        let outcome = PairingOutcome(hostId: nil, code: "cancelled")
        deliverPairingOutcome(outcome)
    }

    private func awaitPairingOutcome(timeout: Duration) async throws -> PairingOutcome {
        try Task.checkCancellation()
        if let outcome = lastPairingOutcome {
            lastPairingOutcome = nil
            return outcome
        }
        let id = UUID()
        let timeoutTask = Task { [weak self] in
            try? await Task.sleep(for: timeout)
            guard !Task.isCancelled else { return }
            self?.failPairingWaiter(id, with: SessionServiceError(.timeout))
        }
        defer { timeoutTask.cancel() }
        return try await withTaskCancellationHandler {
            try Task.checkCancellation()
            return try await withCheckedThrowingContinuation { continuation in
                pairingWaiters[id] = continuation
            }
        } onCancel: { [weak self] in
            Task { @MainActor [weak self] in
                self?.failPairingWaiter(id, with: CancellationError())
            }
        }
    }

    private func failPairingWaiter(_ id: UUID, with error: any Error) {
        pairingWaiters.removeValue(forKey: id)?.resume(throwing: error)
    }

    private func deliverPairingOutcome(_ outcome: PairingOutcome) {
        guard !pairingWaiters.isEmpty else {
            lastPairingOutcome = outcome
            return
        }
        let waiters = pairingWaiters
        pairingWaiters.removeAll()
        for continuation in waiters.values {
            continuation.resume(returning: outcome)
        }
    }

    // MARK: - Hosts and sessions

    func hosts() async throws -> [HostSummary] {
        let hosts = try await call { core in try core.hosts() }
        return hosts.map { host in
            HostSummary(
                hostId: host.hostId,
                online: host.online,
                fingerprint: host.fingerprint,
                protocolVersion: String(host.protocolVersion),
                displayName: host.displayName,
                agentCount: host.agentCount,
                connectedClients: host.connectedClients,
                summaryObservedAtUnixMs: host.summaryObservedAtUnixMs,
                summaryStale: host.summaryStale
            )
        }
    }

    func sessions(hostId: String) async throws -> [SessionSummary] {
        do {
            let sessions = try await call { core in try core.sessions(hostId: hostId) }
            return sessions.map(Self.map(session:))
        } catch let error as SessionServiceError
            where error.code == .timeout || error.code == .unavailable || error.code == .hostOffline {
            // With the broker down the remote list cannot complete, but the
            // encrypted cache is still an authoritative offline view. Return it
            // instead of surfacing a transport timeout.
            let cached = try await cachedSessions(hostId: hostId)
            if !cached.isEmpty { return cached }
            throw error
        }
    }

    func sessionAgents(hostId: String) async throws -> [SessionAgentChoice] {
        let agents = try await call { core in try core.sessionAgents(hostId: hostId) }
        return agents.map { SessionAgentChoice(id: $0.agentId, name: $0.name) }
    }

    func cachedSessions(hostId: String) async throws -> [SessionSummary] {
        let sessions = try await call { core in try core.cachedSessions(hostId: hostId) }
        return sessions.map(Self.map(session:))
    }

    func capabilities(hostId: String, sessionId: String) async throws -> SessionCapabilities {
        let sessions = try await call { core in try core.sessions(hostId: hostId) }
        guard let summary = sessions.first(where: { $0.sessionId == sessionId }) else {
            throw SessionServiceError(.unavailable)
        }
        let view: SessionCapabilitiesView
        if let reported = summary.capabilities {
            view = reported
        } else {
            // The Source did not report capabilities on the summary. Ask Core
            // directly; it fails with `unavailable` instead of inventing them.
            view = try await call { core in try core.capabilities(hostId: hostId, sessionId: sessionId) }
        }
        return Self.map(capabilities: view, running: summary.running)
    }

    // MARK: - Watch

    /// Core has one watch slot. Serialize starts and stops so a late stop
    /// cannot close a replacement watch, and publish the generation only
    /// if this start still represents the reader's latest selection.
    func startWatch(hostId: String, sessionId: String) async throws {
        watchRequest &+= 1
        let request = watchRequest
        let previous = watchTransition
        activeWatch = nil
        activeGeneration = nil
        let transition = Task {
            defer { if watchRequest == request { watchTransition = nil } }
            _ = try? await previous?.value
            guard watchRequest == request else { throw CancellationError() }
            let generation = try await call { core in
                try core.startWatch(
                    hostId: hostId,
                    sessionId: sessionId,
                    baseline: .recent(
                        maxMessages: UInt32(ConversationHistoryLimit.messages),
                        maxBytes: UInt32(ConversationHistoryLimit.bytes)
                    )
                )
            }
            guard watchRequest == request else { throw CancellationError() }
            activeWatch = SessionContext(hostId: hostId, sessionId: sessionId)
            activeGeneration = generation
        }
        watchTransition = transition
        try await transition.value
    }

    func stopWatch() {
        watchRequest &+= 1
        let request = watchRequest
        let previous = watchTransition
        activeWatch = nil
        activeGeneration = nil
        watchTransition = Task {
            defer { if watchRequest == request { watchTransition = nil } }
            _ = try? await previous?.value
            try await call { core in core.stopWatch() }
        }
    }

    func acceptsWatchEvent(_ envelope: SessionEventEnvelope) -> Bool {
        envelope.belongsToActiveWatch(generation: activeGeneration, scope: activeWatch)
    }

    // MARK: - Commands

    func send(
        hostId: String,
        sessionId: String,
        text: String,
        delivery: DeliveryChoice
    ) async throws -> CommandReceipt {
        let bindingDelivery = Self.map(delivery: delivery)
        let view = try await call { core in
            try core.send(
                hostId: hostId,
                sessionId: sessionId,
                text: text,
                delivery: bindingDelivery
            )
        }
        return Self.map(command: view, delivery: delivery)
    }

    func stop(hostId: String, sessionId: String) async throws -> CommandReceipt {
        let view = try await call { core in try core.stop(hostId: hostId, sessionId: sessionId) }
        return Self.map(command: view, delivery: nil)
    }

    // MARK: - Pending queue

    func pendingQueue(hostId: String, sessionId: String) async throws -> QueueSnapshot {
        let view = try await call { core in
            try core.pendingQueue(hostId: hostId, sessionId: sessionId)
        }
        return Self.map(queue: view)
    }

    func updateQueueItem(
        hostId: String,
        sessionId: String,
        itemId: String,
        action: QueueAction,
        text: String
    ) async throws -> QueueMutation {
        let bindingAction = Self.map(queueAction: action)
        let view = try await call { core in
            try core.updatePendingQueue(
                hostId: hostId,
                sessionId: sessionId,
                itemId: itemId,
                action: bindingAction,
                text: text
            )
        }
        let receipt = Self.map(command: view.receipt, delivery: nil)
        return QueueMutation(
            itemID: view.itemId,
            action: QueueAction(rawValue: view.action) ?? action,
            operation: OperationReceipt(
                operationId: view.operationId,
                kind: .control,
                scope: OperationScope(
                    instanceId: instanceId,
                    hostId: view.hostId,
                    sessionId: view.sessionId
                ),
                status: Self.map(operationStatus: receipt.status),
                receipt: receipt,
                reply: nil,
                content: nil,
                readError: nil
            )
        )
    }

    // MARK: - Wait

    func beginWait(hostId: String, sessionId: String, timeoutMs: UInt64) async throws -> String {
        return try await call { core in
            try core.beginWait(hostId: hostId, sessionId: sessionId, timeoutMs: timeoutMs)
        }
    }

    func takeWaitResult(waitId: String, waitMs: UInt64) async throws -> WaitResult? {
        let view = try await call { core in
            try core.takeWaitResult(waitId: waitId, waitMs: waitMs)
        }
        return view.map(Self.map(wait:))
    }

    func cancelWait(waitId: String) async throws -> Bool {
        return try await call { core in try core.cancelWait(waitId: waitId) }
    }

    // MARK: - Questions

    func listQuestions(hostId: String, sessionId: String, cursor: String) async throws -> QuestionPage {
        let page = try await call { core in
            try core.listQuestions(hostId: hostId, sessionId: sessionId, cursor: cursor)
        }
        return Self.map(page: page)
    }

    func question(hostId: String, sessionId: String, batchId: String) async throws -> QuestionBatch {
        let batch = try await call { core in
            try core.getQuestion(hostId: hostId, sessionId: sessionId, batchId: batchId)
        }
        return Self.map(questionBatch: batch)
    }

    func answerQuestion(
        hostId: String,
        sessionId: String,
        batch: QuestionBatch,
        answers: [QuestionAnswer]
    ) async throws -> CommandReceipt {
        let bindingBatch = Self.map(questionBatch: batch)
        let bindingAnswers = answers.map(Self.map(answer:))
        let view = try await call { core in
            try core.answerQuestion(
                hostId: hostId,
                sessionId: sessionId,
                batch: bindingBatch,
                answers: bindingAnswers
            )
        }
        return Self.map(command: view, delivery: nil)
    }

    func cancelQuestionAnswer(
        hostId: String,
        sessionId: String,
        commandId: String
    ) async throws -> Bool {
        return try await call { core in
            try core.cancelQuestionAnswer(
                hostId: hostId,
                sessionId: sessionId,
                commandId: commandId
            )
        }
    }

    func requestQuestionAnswerCancel(
        hostId: String,
        sessionId: String,
        commandId: String
    ) async throws -> QuestionCancelReceipt {
        let view = try await call { core in
            try core.requestQuestionAnswerCancel(
                hostId: hostId,
                sessionId: sessionId,
                commandId: commandId
            )
        }
        return QuestionCancelReceipt(
            commandID: view.commandId,
            cancellationRequested: view.cancellationRequested
        )
    }

    // MARK: - Approvals

    func approvals(hostId: String, sessionId: String) async throws -> [Approval] {
        let approvals = try await call { core in try core.approvals(hostId: hostId, sessionId: sessionId) }
        return approvals.map(Self.map(approval:))
    }

    func approval(hostId: String, approvalId: String) async throws -> Approval {
        let view = try await call { core in
            try core.getApproval(hostId: hostId, approvalId: approvalId)
        }
        return Self.map(approval: view)
    }

    func resolveApproval(
        hostId: String,
        sessionId: String,
        approvalId: String,
        version: Int,
        digestHex: String,
        allow: Bool
    ) async throws -> Approval {
        // The exact Host-scoped read, not the pending list, owns the guard the
        // decision is bound to. A changed, resolved or out-of-scope request is
        // refused before any decision is submitted.
        let reviewed = try await call { core in
            try core.getApproval(hostId: hostId, approvalId: approvalId)
        }
        guard reviewed.sessionId == sessionId else {
            throw SessionServiceError(.conflict)
        }
        guard reviewed.state == "pending" else {
            throw SessionServiceError(.staleApproval)
        }
        guard reviewed.version == Int64(version),
              reviewed.digestHex.caseInsensitiveCompare(digestHex) == .orderedSame else {
            throw SessionServiceError(.staleApproval)
        }
        _ = try await call { core in
            try core.resolveApproval(
                hostId: hostId,
                sessionId: sessionId,
                approvalId: approvalId,
                version: Int64(version),
                digestHex: digestHex,
                allow: allow
            )
        }
        var mapped = Self.map(approval: reviewed)
        mapped.state = allow ? .allowed : .rejected
        return mapped
    }

    // MARK: - Drafts

    func saveDraft(hostId: String, sessionId: String, text: String) async throws {
        try await call { core in try core.saveDraft(hostId: hostId, sessionId: sessionId, text: text) }
    }

    func loadDraft(hostId: String, sessionId: String) async throws -> String? {
        return try await call { core in try core.loadDraft(hostId: hostId, sessionId: sessionId) }
    }

    func clearDraft(hostId: String, sessionId: String) async throws {
        try await call { core in try core.clearDraft(hostId: hostId, sessionId: sessionId) }
    }

    // MARK: - Diagnostics

    func diagnosticsCapture(refresh: Bool) async throws -> DiagnosticsCapture {
        // Core owns one immutable capture. `diagnosticsSnapshot` returns the
        // existing bytes; only `refreshDiagnostics` replaces them. The model
        // parses and shares exactly these bytes; there is no second export or
        // Swift-side redaction pass.
        let view = try await call { core in
            if refresh {
                return try core.refreshDiagnostics()
            }
            return try core.diagnosticsSnapshot()
        }
        return DiagnosticsCapture(
            text: view.text,
            bytes: Data(view.bytes),
            localHostRefs: view.hosts.reduce(into: [:]) { refs, host in
                // Duplicate labels are impossible from Core; last-write-wins
                // keeps a malformed binding from trapping.
                refs[host.label] = host.hostRef
            },
            redactionFields: view.redactionFields,
            appVersion: view.appVersion,
            coreVersion: view.coreVersion
        )
    }

    func clearDiagnostics() async throws {
        try await call { core in try core.clearDiagnostics() }
    }

    /// Local-only Host decoration for the captured labels.
    ///
    /// The capture carries the profile-scoped `host_ref` per anonymous label.
    /// Only a currently signed-in managed profile can resolve a confirmed
    /// directory name; a standalone profile, missing entitlement, an offline
    /// directory or an ambiguous/foreign reference stays anonymous. The OS
    /// family is included once the verified directory exposes it; today the
    /// binding has no such field, so only the name is decorated.
    func diagnosticsLocalHosts(for capture: DiagnosticsCapture) async -> [DiagnosticsLocalHost] {
        guard !capture.localHostRefs.isEmpty else { return [] }
        guard let directory = try? await cloudHosts() else { return [] }
        var byID: [String: CloudDirectoryHost] = [:]
        for host in directory {
            byID[host.hostId] = host
        }
        return capture.localHostRefs.compactMap { label, ref in
            guard let host = byID[ref],
                  case .authorized = host.access,
                  !host.displayName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                return nil
            }
            return DiagnosticsLocalHost(
                label: label,
                displayName: host.displayName,
                osFamily: nil
            )
        }
    }

    // MARK: - Device lifecycle

    func forgetDevice() async throws {
        try await call { core in try core.forgetDevice() }
        stopWatch()
    }

    func revoke() async throws {
        try await call { core in try core.revoke() }
        stopWatch()
    }

    // MARK: - Core calls

    /// Runs one binding call on the Core queue with typed error mapping.
    func call<T: Sendable>(_ body: @escaping @Sendable (MobileCore) throws -> T) async throws -> T {
        let handle = coreHandle
        do {
            return try await withCheckedThrowingContinuation { continuation in
                Self.callQueue.async {
                    continuation.resume(with: Result { try body(handle.core) })
                }
            }
        } catch let error as MobileError {
            throw SessionServiceError(Self.map(error: error))
        } catch let error as SessionServiceError {
            throw error
        } catch {
            throw SessionServiceError(.internalError)
        }
    }
}

// MARK: - Pairing outcome

private struct PairingOutcome {
    let hostId: String?
    let code: String?
}
