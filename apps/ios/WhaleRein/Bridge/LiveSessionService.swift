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
final class LiveSessionService: SessionService, AppStateProviding {
    private let controllerHandle: ControllerHandle
    private var controller: MobileAppController { controllerHandle.controller }
    let instanceId: String
    let appVersion: String

    /// Shared controller for pairing, the conversation, queue, catalog and wait.
    private var appStateBridgeStorage: AppStateBridge?

    var coreRevision: String { WhaleReinMobile.coreRevision() }

    /// Pairing is one domain of the shared controller on a live service.
    var pairingUsesAppState: Bool { true }

    // Core startup and shutdown can wait for default-QoS Rust threads.
    private nonisolated static let coreQueue = DispatchQueue(
        label: "com.whalerein.ios.core-lifecycle",
        qos: .default
    )

    private final class ControllerHandle: @unchecked Sendable {
        // The owning retain is released on the lifecycle queue because the
        // final UniFFI release joins the Rust runtime thread.
        private let reference: Unmanaged<MobileAppController>
        var controller: MobileAppController { reference.takeUnretainedValue() }

        init(_ controller: MobileAppController) {
            reference = .passRetained(controller)
        }

        deinit {
            let reference = self.reference
            LiveSessionService.coreQueue.async { reference.release() }
        }
    }

    // MARK: - Construction

    /// Opens the materialized config and its controller off the main actor,
    /// then installs the service on the main actor.
    static func open(
        configPath: URL,
        appVersion: String,
        instanceId: String,
        diagnosticSink: (any CoreDiagnosticSink)? = nil,
        secretStore: @escaping @Sendable () throws -> any SecretStore
    ) async throws -> LiveSessionService {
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
            return LiveSessionService(
                controllerHandle: handle,
                appVersion: appVersion,
                instanceId: instanceId
            )
        } catch let error as FfiError {
            throw SessionServiceError(Self.appErrorCode(error.code))
        }
    }

    private init(controllerHandle: ControllerHandle, appVersion: String, instanceId: String) {
        self.controllerHandle = controllerHandle
        self.instanceId = instanceId
        self.appVersion = appVersion
    }

    // MARK: - Pairing

    func pairingStart(invitation: String) async throws -> PairingPrompt {
        try await requireAppState().pair(invitation: invitation)
    }

    func pairingDecide(approved: Bool, expectedFingerprint: String?) async throws {
        try await requireAppState().decidePairing(
            approved: approved,
            expectedFingerprint: expectedFingerprint
        )
    }

    func pairingCancel() async {
        guard let bridge = appStateBridge(hostId: "", sessionId: "") else { return }
        await bridge.cancelPairing()
    }

    // MARK: - Hosts and sessions

    func sessionAgents(hostId: String) async throws -> [SessionAgentChoice] {
        try await dispatchAppState(.loadSessionAgents(hostId: hostId))
        let bridge = try requireAppState()
        bridge.refresh(.sessionManagement)
        guard let management = bridge.sessionManagement else {
            throw SessionServiceError(.unavailable)
        }
        if let error = management.agentsError {
            throw SessionServiceError(Self.appErrorCode(error))
        }
        return management.agents.map { SessionAgentChoice(id: $0.agentId, name: $0.name) }
    }

    // MARK: - Drafts

    func saveDraft(hostId: String, sessionId: String, text: String) async throws {
        try await dispatchAppState(.saveDraft(
            session: SessionRef(hostId: hostId, sessionId: sessionId),
            text: text
        ))
    }

    func loadDraft(hostId: String, sessionId: String) async throws -> String? {
        do {
            return try requireAppState().readDraft(hostId: hostId, sessionId: sessionId)
        } catch {
            throw mapAppStateError(error)
        }
    }

    func clearDraft(hostId: String, sessionId: String) async throws {
        try await dispatchAppState(.clearDraft(
            session: SessionRef(hostId: hostId, sessionId: sessionId)
        ))
    }

    // MARK: - Diagnostics

    func diagnosticsCapture(refresh: Bool) async throws -> DiagnosticsCapture {
        // Core owns one immutable capture. `LoadDiagnostics` returns the
        // existing bytes; only `RefreshDiagnostics` replaces them. The model
        // parses and shares exactly these bytes; there is no second export or
        // Swift-side redaction pass.
        try await dispatchAppState(refresh ? .refreshDiagnostics : .loadDiagnostics)
        let bridge = try requireAppState()
        bridge.refresh(.diagnostics)
        guard let snapshot = bridge.diagnostics, !snapshot.documentText.isEmpty else {
            throw SessionServiceError(.unavailable)
        }
        return DiagnosticsCapture(
            text: snapshot.documentText,
            bytes: snapshot.document,
            localHostRefs: snapshot.hosts.reduce(into: [:]) { refs, host in
                // Duplicate labels are impossible from Core; last-write-wins
                // keeps a malformed snapshot from trapping.
                refs[host.label] = host.hostRef
            },
            redactionFields: snapshot.redactedFields,
            appVersion: appVersion,
            coreVersion: coreRevision
        )
    }

    func clearDiagnostics() async throws {
        try await dispatchAppState(.clearDiagnostics)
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
        try await dispatchAppState(.forgetDevice)
    }

    func revoke() async throws {
        try await dispatchAppState(.revokeDevice)
    }
}

@MainActor
extension LiveSessionService {
    /// Dispatch through the shared controller, mapping binding errors into the
    /// domain error type every presentation layer already handles.
    func dispatchAppState(_ action: AppAction) async throws {
        do {
            try await requireAppState().dispatch(action)
        } catch {
            throw mapAppStateError(error)
        }
    }

    func mapAppStateError(_ error: Error) -> Error {
        if let error = error as? FfiError {
            return SessionServiceError(Self.appErrorCode(error.code))
        }
        return error
    }

    /// The shared controller or a typed failure when this service has none.
    func requireAppState() throws -> AppStateBridge {
        guard let bridge = appStateBridge(hostId: "", sessionId: "") else {
            throw SessionServiceError(.unavailable)
        }
        return bridge
    }

    /// Lazily create the shared Rust controller used for auxiliary reads.
    func appStateBridge(hostId: String, sessionId: String) -> AppStateBridge? {
        if let appStateBridgeStorage { return appStateBridgeStorage }
        let bridge = AppStateBridge(controller: controller)
        appStateBridgeStorage = bridge
        return bridge
    }
}
