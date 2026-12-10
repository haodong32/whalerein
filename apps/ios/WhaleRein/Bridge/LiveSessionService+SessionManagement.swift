// Live session-management adapter over the shared Rust application state.
//
// Every value comes from one `AppController` dispatch and its immutable
// snapshot; this file only maps those projections into the app's domain values
// so the views can stay testable against fixtures. No policy is re-derived
// here: create/fork/selection outcomes, catalog staleness and capability
// decisions all stay in Rust.

import Foundation
import WhaleReinMobile

extension LiveSessionService: SessionManagementService {
    func sessionCreateSupported(hostId: String) async throws -> Bool {
        try await dispatchAppState(.loadSessionCreateSupport(hostId: hostId))
        let management = try managementSnapshot()
        if let error = management.createSupportedError {
            throw SessionServiceError(Self.appErrorCode(error))
        }
        guard management.createSupportedKnown, management.agentsHostId == hostId else {
            throw SessionServiceError(.unavailable)
        }
        return management.createSupported
    }

    func sessionCreateAgents(hostId: String) async throws -> [SessionAgentChoice]? {
        try await dispatchAppState(.loadSessionCreateAgents(hostId: hostId))
        let management = try managementSnapshot()
        if let error = management.agentsError {
            throw SessionServiceError(Self.appErrorCode(error))
        }
        return management.agents
            .filter { $0.availability == "online" || $0.availability == "unspecified" }
            .map { SessionAgentChoice(id: $0.agentId, name: $0.name) }
    }

    func sessionDetails(hostId: String, sessionId: String) async throws -> SessionDetail {
        let session = SessionRef(hostId: hostId, sessionId: sessionId)
        try await dispatchAppState(.loadSessionDetails(session: session))
        let management = try managementSnapshot()
        if let detail = management.details,
           detail.hostId == hostId,
           detail.sessionId == sessionId {
            return detail
        }
        if let error = management.detailsError {
            throw SessionServiceError(Self.appErrorCode(error))
        }
        throw SessionServiceError(.unavailable)
    }

    func createSession(hostId: String, input: SessionCreateInput) async throws -> SessionCreateOutcome {
        try await dispatchAppState(
            .createSession(
                hostId: hostId,
                request: SessionCreateRequest(
                    cwd: input.cwd,
                    workspaceId: input.workspaceId,
                    agentPreset: input.agentPreset,
                    preferredSessionId: input.preferredSessionId,
                    instanceId: nil
                )
            )
        )
        let management = try managementSnapshot()
        let create = management.create
        let status = Self.mutationStatus(for: create.status)
        let receipt = SessionMutationReceipt(
            kind: .create,
            hostId: hostId,
            sessionId: create.sessionId,
            status: status,
            command: Self.commandReceipt(create.command),
            lifecycle: Self.lifecycle(
                disposition: create.disposition,
                warningCode: create.warningCode,
                operationId: create.operationId,
                phase: create.phase,
                reasonCode: create.reasonCode,
                retryable: create.retryable,
                reconcileMode: create.reconcileMode,
                reconcileKey: create.reconcileKey
            )
        )
        // A confirmed identity survives a failed follow-up detail read; the
        // failure is reported beside the identity, not as a create failure.
        var detail: SessionDetail?
        var detailError: AppErrorCode?
        if status == .confirmed, let sessionId = create.sessionId {
            do {
                detail = try await sessionDetails(hostId: hostId, sessionId: sessionId)
            } catch {
                detailError = (error as? SessionServiceError)?.code ?? .internalError
            }
        }
        return SessionCreateOutcome(
            hostId: hostId,
            receipt: receipt,
            sessionId: create.sessionId,
            session: detail,
            detailError: detailError
        )
    }

    func forkSession(hostId: String, sessionId: String) async throws -> SessionForkOutcome {
        try await dispatchAppState(
            .forkSessionAt(session: SessionRef(hostId: hostId, sessionId: sessionId))
        )
        let management = try managementSnapshot()
        let fork = management.fork
        let status = Self.mutationStatus(for: fork.status)
        let receipt = SessionMutationReceipt(
            kind: .fork,
            hostId: hostId,
            sessionId: fork.childSessionId ?? sessionId,
            status: status,
            command: Self.commandReceipt(fork.command),
            lifecycle: Self.lifecycle(
                disposition: fork.disposition,
                warningCode: fork.warningCode,
                operationId: fork.operationId,
                phase: fork.phase,
                reasonCode: fork.reasonCode,
                retryable: fork.retryable,
                reconcileMode: fork.reconcileMode,
                reconcileKey: fork.reconcileKey
            )
        )
        let child: SessionDetail? = fork.child
        let childError: AppErrorCode? = fork.childError.map(Self.appErrorCode)
            ?? (fork.childSessionId != nil && child == nil && status == .confirmed
                ? .unavailable
                : nil)
        return SessionForkOutcome(
            hostId: hostId,
            parentSessionId: fork.parentSessionId ?? sessionId,
            receipt: receipt,
            sessionId: fork.childSessionId,
            workingDirectory: fork.workingDirectory,
            workingDirectoryError: fork.workingDirectoryError.map(Self.appErrorCode),
            child: child,
            childDetailError: childError
        )
    }

    func sessionModelCatalog(hostId: String, sessionId: String) async throws -> ModelCatalog {
        try await dispatchAppState(
            .loadSessionModelCatalog(session: SessionRef(hostId: hostId, sessionId: sessionId))
        )
        let management = try managementSnapshot()
        if let catalog = management.catalog {
            return catalog
        }
        if let error = management.catalogError {
            throw SessionServiceError(Self.appErrorCode(error))
        }
        throw SessionServiceError(.unavailable)
    }

    func readSessionModel(hostId: String, sessionId: String) async throws -> SessionModelState {
        try await dispatchAppState(
            .loadSessionModel(session: SessionRef(hostId: hostId, sessionId: sessionId))
        )
        let management = try managementSnapshot()
        if let model = management.sessionModel {
            return SessionModelState(
                pending: model.pending,
                lastUsed: model.lastUsed,
                defaultSelection: model.defaultSelection,
                defaultIsFallback: model.defaultIsFallback,
                next: model.next,
                pendingKnown: model.pendingKnown
            )
        }
        if let error = management.sessionModelError {
            throw SessionServiceError(Self.appErrorCode(error))
        }
        throw SessionServiceError(.unavailable)
    }

    func selectSessionModel(
        hostId: String,
        sessionId: String,
        choice: ModelChoice
    ) async throws -> ModelSelectionOutcome {
        let session = SessionRef(hostId: hostId, sessionId: sessionId)
        do {
            try await dispatchAppState(
                .selectModelAt(
                    session: session,
                    provider: choice.provider,
                    model: choice.model,
                    effort: choice.effort
                )
            )
        } catch {
            throw mapAppStateError(error)
        }
        let management = try managementSnapshot()
        let selection = management.selection
        let receipt = SessionMutationReceipt(
            kind: .model,
            hostId: hostId,
            sessionId: sessionId,
            status: Self.mutationStatus(for: selection.status),
            command: Self.commandReceipt(selection.command),
            lifecycle: nil
        )
        return ModelSelectionOutcome(
            hostId: hostId,
            sessionId: sessionId,
            receipt: receipt,
            selected: selection.selected,
            effectScope: selection.effectScope,
            defaultPersistence: selection.defaultPersistence
        )
    }

    // MARK: - Mapping

    private func managementSnapshot() throws -> SessionManagementSnapshot {
        let bridge = try requireAppState()
        bridge.refresh(.sessionManagement)
        guard let management = bridge.sessionManagement else {
            throw SessionServiceError(.unavailable)
        }
        return management
    }

    private static func commandReceipt(_ view: AppCommandView?) -> CommandReceipt {
        guard let view else {
            return CommandReceipt(
                commandId: "",
                requestId: "",
                status: .uncertain,
                delivery: nil
            )
        }
        return CommandReceipt(
            commandId: view.commandId ?? "",
            requestId: view.requestId ?? "",
            status: commandStatus(view.status),
            delivery: nil,
            messageId: view.messageId
        )
    }

    private static func commandStatus(_ status: AppCommandStatus) -> CommandStatus {
        switch status {
        case .settled: return .confirmed
        case .accepted, .submitted: return .accepted
        case .rejected: return .rejected
        case .uncertain, .idle: return .uncertain
        }
    }

    private static func mutationStatus(for status: MutationStatus) -> OperationStatus {
        switch status {
        case .confirmed: return .confirmed
        case .uncertain: return .uncertain
        case .failed: return .failed
        case .submitting: return .accepted
        case .idle: return .uncertain
        }
    }

    private static func lifecycle(
        disposition: String?,
        warningCode: String?,
        operationId: String?,
        phase: String?,
        reasonCode: String?,
        retryable: Bool,
        reconcileMode: String?,
        reconcileKey: String?
    ) -> SessionLifecycle? {
        guard let disposition else { return nil }
        return SessionLifecycle(
            disposition: disposition,
            warningCode: warningCode,
            operationId: operationId,
            phase: phase,
            reasonCode: reasonCode,
            retryable: retryable,
            reconcileMode: reconcileMode,
            reconcileKey: reconcileKey
        )
    }

    /// Preserve the fixture/domain disposition rule for tests and adapters.
    static func mutationStatus(forDisposition disposition: String) -> OperationStatus {
        switch disposition.uppercased() {
        case "READY", "READY_WITH_WARNING": return .confirmed
        case "FAILED": return .failed
        default: return .uncertain
        }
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

    private static func sessionError(_ error: Error) -> SessionServiceError {
        if let serviceError = error as? SessionServiceError { return serviceError }
        return SessionServiceError(error.appErrorCode)
    }
}
