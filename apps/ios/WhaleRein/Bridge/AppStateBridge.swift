// Thin bridge between the Rust application state machine and SwiftUI.
//
// The bridge owns no business policy: it stores the immutable store snapshots it
// receives, applies high-frequency preview deltas, and forwards user intents to
// `MobileAppController`. Every rule (delivery choice, effective model, history
// merge, approvals, recovery) is decided in Core's `app_state` module.

import Foundation
import Observation
import WhaleReinMobile

/// Streaming reply state assembled from `LiveDelta` values.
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
    var lastErrorCode: ErrorCode?

    /// App-owned root directory for staged attachment downloads on the active instance.
    var dataDirectory: URL = AppStorageLocations.applicationSupportDirectory()
    /// UI-only host and agent filters in the session switcher.
    var selectedHostId: String?
    var selectedAgentId: String?
    var hostsLoadStatus: LoadStatus = .idle
    var hostsLoadError: AppErrorCode?

    /// UI-only conversation view state (disclosure toggles, draft text, in-flight flags).
    var openSessionTitle: String = ""
    var draftText: String = ""
    var selectedDelivery: AppDeliveryChoice?
    var expandedBlockIds: Set<String> = []
    var isSending = false
    var resolvingApprovalId: String?
    var submittingQuestionBatchId: String?
    var conversationActionError: L10nKey?
    var scrollToBottomNonce: Int = 0

    @ObservationIgnored var pairingWaiters: [UUID: PairingWaiter] = [:]
    @ObservationIgnored var draftSaveTask: Task<Void, Never>?
    @ObservationIgnored var conversationLifecycleTask: Task<Void, Never>?
    @ObservationIgnored var conversationGeneration: UInt64 = 0
    @ObservationIgnored var hostMonitorTask: Task<Void, Never>?
    @ObservationIgnored var hostMonitorGeneration: UInt64 = 0
    @ObservationIgnored var inFlightModelLoadKey: String?

    struct PairingWaiter {
        let predicate: (PairingSnapshot) -> Bool
        let continuation: CheckedContinuation<PairingSnapshot, Error>
        let timeout: Task<Void, Never>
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

    private init(controllerHandle: ControllerHandle) {
        self.controllerHandle = controllerHandle
        let observer = BridgeObserver()
        self.observer = observer
        observer.bridge = self
        subscription = controllerHandle.controller.subscribe(observer: observer)
        apply(controllerHandle.controller.snapshot(scope: .all))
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

    static func scenario(_ id: String) throws -> AppStateBridge {
        AppStateBridge(controller: try MobileAppController.scenario(scenarioId: id))
    }

    static func fixture(_ json: String) throws -> AppStateBridge {
        AppStateBridge(controller: try MobileAppController.fixture(json: json))
    }

    var scenarioId: String? { controller.scenarioId() }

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

    func refresh(_ scope: StoreScope) {
        apply(controller.snapshot(scope: scope))
    }

    func readDraft(hostId: String, sessionId: String) throws -> String? {
        try controller.readDraft(hostId: hostId, sessionId: sessionId)
    }

    // MARK: - Error classification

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
        case .selectionRequired, .instanceUnavailable, .unavailable: return .unavailable
        case .approvalDigestMismatch, .unknownResult, .payloadTooLarge,
             .rateLimited, .channelMismatch, .hostRejected,
             .internal, .other:
            return .internalError
        }
    }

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

    // MARK: - Snapshot & delta ingestion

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
    }

    func resetLivePreview() {
        live.reset()
    }

    private func matchesOpenSession(_ session: SessionRef) -> Bool {
        session.hostId == openHostId && session.sessionId == openSessionId
    }

    func apply(_ delta: LiveDelta) {
        switch delta {
        case let .textDelta(session, attemptId, _, chunk, replace, incomplete):
            guard matchesOpenSession(session) else { return }
            applyText(attemptId: attemptId, chunk: chunk, replace: replace, incomplete: incomplete, reasoning: false)
        case let .reasoningDelta(session, attemptId, _, chunk, replace, incomplete):
            guard matchesOpenSession(session) else { return }
            applyText(attemptId: attemptId, chunk: chunk, replace: replace, incomplete: incomplete, reasoning: true)
        case let .toolDelta(session, callId, name, summary, state, progress, failureCode):
            guard matchesOpenSession(session) else { return }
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
        case let .attemptEnded(session, attemptId, _, committed):
            guard matchesOpenSession(session) else { return }
            guard live.attemptId == attemptId || live.attemptId == nil else { return }
            if committed {
                live.reset()
            } else {
                live.incomplete = true
            }
        case let .messageCommitted(session, _):
            guard matchesOpenSession(session) else { return }
            live.reset()
        default:
            break
        }
    }

    private func applyText(
        attemptId: String,
        chunk: String,
        replace: Bool,
        incomplete: Bool,
        reasoning: Bool
    ) {
        if live.attemptId != attemptId {
            live.reset()
            live.attemptId = attemptId
        }
        if reasoning {
            live.reasoning = replace ? chunk : live.reasoning + chunk
        } else {
            live.text = replace ? chunk : live.text + chunk
        }
        live.incomplete = incomplete
    }
}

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
