// Live operation-recovery adapter over the shared projection.
//
// This file is the only place that maps retained operation records into the app
// contract. It performs reads and the Core status lookup; it never sends a
// message or resumes pairing.

import Foundation
import WhaleReinMobile

extension LiveSessionService: OperationRecoveryService {
    func listRetainedOperations() async throws -> [OperationReceipt] {
        try await dispatchAppState(.loadRetainedOperations)
        let bridge = try requireAppState()
        bridge.refresh(.shell)
        guard let shell = bridge.shell else {
            throw SessionServiceError(.unavailable)
        }
        return (shell.retainedOperations + shell.pendingOperations)
            .map { Self.operationReceipt(from: $0, instanceId: instanceId) }
    }

    func recoverSend(operationId: String, follow: Bool) async throws -> OperationReceipt {
        // A retained control or pairing operation is recovered through the
        // shared state machine under the same original identity.
        try await dispatchAppState(.loadRetainedOperations)
        let bridge = try requireAppState()
        bridge.refresh(.shell)
        if bridge.shell?.pendingOperations.contains(where: {
            $0.operationId == operationId
        }) == true {
            try await dispatchAppState(.recoverPendingCommand(operationId: operationId))
            bridge.refresh(.shell)
            let pending = bridge.shell?.pendingOperations ?? []
            guard let recovered = pending.first(where: { $0.operationId == operationId }) else {
                throw SessionServiceError(.unavailable)
            }
            return Self.operationReceipt(from: recovered, instanceId: instanceId)
        }
        // The retained-send path resolves the original operation identity and
        // optionally follows its exact reply and content.
        try await dispatchAppState(.recoverRetainedSend(
            operationId: operationId,
            follow: follow
        ))
        bridge.refresh(.shell)
        guard let recovered = bridge.shell?.retainedOperations
            .first(where: { $0.operationId == operationId }) else {
            throw SessionServiceError(.unavailable)
        }
        return Self.operationReceipt(from: recovered, instanceId: instanceId)
    }

    func readMessage(_ reference: MessageReference) async throws -> ConversationMessage {
        let binding = AppMessageReference(
            session: SessionRef(
                hostId: reference.hostId,
                sessionId: reference.sessionId
            ),
            messageId: reference.messageId,
            sourceLocator: reference.sourceLocator,
            projectionId: reference.projectionId
        )
        try await dispatchAppState(.readHistoryMessage(reference: binding))
        let bridge = try requireAppState()
        bridge.refresh(.shell)
        guard let read = bridge.shell?.lastReadMessage,
              read.reference.messageId == reference.messageId,
              let message = read.message else {
            let code = bridge.shell?.lastReadMessage?.error
                .map(LiveSessionService.appErrorCode) ?? .unavailable
            throw SessionServiceError(code)
        }
        return ConversationProjection.message(from: message)
    }

    static func operationReceipt(
        from view: AppRetainedOperation,
        instanceId: String
    ) -> OperationReceipt {
        let scope: OperationScope?
        if let hostId = view.hostId,
           let sessionId = view.sessionId,
           !hostId.isEmpty,
           !sessionId.isEmpty {
            scope = OperationScope(
                instanceId: instanceId,
                hostId: hostId,
                sessionId: sessionId
            )
        } else {
            scope = nil
        }
        return OperationReceipt(
            operationId: view.operationId,
            kind: OperationKind(bindingLabel: view.kind),
            scope: scope,
            status: OperationStatus(bindingLabel: view.status),
            receipt: commandReceipt(view.receipt),
            reply: view.reply.map { Self.map(reply: $0) },
            content: view.content.map { ConversationProjection.message(from: $0) },
            readError: view.readError.map {
                LiveSessionService.appErrorCode($0).rawValue
            }
        )
    }

    private static func commandReceipt(_ view: AppCommandView?) -> CommandReceipt? {
        guard let view else { return nil }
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

    static func map(reply view: AppSendReply) -> MessageReply {
        switch view {
        case .pending:
            return .pending
        case .committed(let reference):
            return .committed(
                reference: MessageReference(
                    hostId: reference.session.hostId,
                    sessionId: reference.session.sessionId,
                    messageId: reference.messageId,
                    sourceLocator: reference.sourceLocator,
                    projectionId: reference.projectionId
                )
            )
        case .inputRequired(let kinds, let operation, _):
            return .inputRequired(kinds: kinds, operation: operation)
        case .uncertain:
            return .uncertain
        }
    }
}
