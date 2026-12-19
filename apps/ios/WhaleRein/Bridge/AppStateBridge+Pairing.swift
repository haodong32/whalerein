// Standalone pairing flow and waiter coordination on AppStateBridge.

import Foundation
import WhaleReinMobile

@MainActor
extension AppStateBridge {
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
            await dispatchBestEffort(.pairingCancel)
            throw pairingError(error)
        }
        guard let prompt = pairing.prompt else {
            let code = Self.pairingErrorCode(pairing.outcome?.code)
            throw SessionServiceError(code)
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
            expiresAt: Date(timeIntervalSince1970: Double(prompt.expiresAtUnixMs) / 1000)
        )
    }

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
        let code = Self.pairingErrorCode(pairing.outcome?.code)
        throw SessionServiceError(code)
    }

    func cancelPairing() async {
        await dispatchBestEffort(.pairingCancel)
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
        case "protocol_version_incompatible": return .protocolVersionIncompatible
        case "conflict": return .conflict
        case "unavailable": return .unavailable
        case "not_paired": return .notPaired
        case nil: return .internalError
        default: return .internalError
        }
    }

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
                    self?.resolvePairingWaiter(id, with: .failure(SessionServiceError(.timeout)))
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

    func resolvePairingWaiters(_ pairing: PairingSnapshot) {
        let ready = pairingWaiters.compactMap { id, waiter in
            waiter.predicate(pairing) ? id : nil
        }
        for id in ready {
            resolvePairingWaiter(id, with: .success(pairing))
        }
    }
}
