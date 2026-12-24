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
    struct Block: Sendable, Equatable {
        let blockId: String
        let reasoning: Bool
        var text: String
    }

    var attemptId: String?
    var blocks: [Block] = []
    var tools: [ToolView] = []
    var incomplete = false

    var text: String {
        blocks.filter { !$0.reasoning }.map(\.text).joined(separator: "\n\n")
    }

    var reasoning: String {
        blocks.filter(\.reasoning).map(\.text).joined(separator: "\n\n")
    }

    var isEmpty: Bool {
        blocks.allSatisfy { $0.text.isEmpty } && tools.isEmpty
    }

    mutating func reset() {
        self = LiveReplyState()
    }
}

enum DefaultHostSelectionResult {
    case success
    case failure(AppErrorCode)
    case superseded
}

@MainActor
@Observable
final class AppStateBridge {
    /// Generation-bound target for one scoped action. The Core conversation's
    /// open generation advances on close, pause and reopen, so a target
    /// captured before any of those cannot retarget the next lifecycle.
    struct ScopedConversationTarget {
        let session: SessionRef
        let generation: UInt64
    }

    private(set) var shell: ShellSnapshot?
    private(set) var sessionList: SessionListSnapshot?
    private(set) var conversation: ConversationSnapshot?
    private(set) var sessionManagement: SessionManagementSnapshot?
    private(set) var attachments: AttachmentsSnapshot?
    private(set) var diagnostics: DiagnosticsSnapshot?
    private(set) var live = LiveReplyState()
    var lastErrorCode: ErrorCode?
    /// Called when Core's authoritative shell access state changes.
    @ObservationIgnored var onAccessStateChanged: ((AccessState) -> Void)?
    /// Last access state published to the runtime for change detection.
    @ObservationIgnored private var lastAccessState: AccessState = .none
    /// Called when Core's authoritative shell auth state changes. The runtime
    /// reconciles so a Cloud session that ended outside an explicit app action
    /// (a 401 discovered by any refresh, account disable, revoked session, or
    /// remote forget) leaves the paired workbench instead of stranding it.
    @ObservationIgnored var onAuthStateChanged: ((AuthState) -> Void)?
    /// Last auth state published to the runtime for change detection.
    @ObservationIgnored private var lastAuthState: AuthState?
    /// Called once when a Host connection enters a terminal authority-loss
    /// state after having been non-terminal. The runtime re-reads the shell so
    /// session revocation or Host removal ends the paired workbench instead of
    /// leaving a Retry that cannot succeed.
    @ObservationIgnored var onHostAuthorityLost: (() -> Void)?
    /// Called after every published store snapshot. The shell uses it to
    /// reconcile the root and the Cloud projection with Core's pushed state
    /// instead of polling or re-issuing a read.
    @ObservationIgnored var onProjectionChanged: (() -> Void)?
    @ObservationIgnored private var terminalAuthorityHosts: Set<String> = []
    @ObservationIgnored private var hasTerminalAuthorityBaseline = false

    /// Shell-owned per-instance directory (`AppInstance.shellDirectory`) for
    /// staged attachment downloads. It is deliberately outside Core's exclusive
    /// instance `data_dir`, so this name must not be read as a Core path: Core
    /// only writes the destination paths the shell hands it.
    var shellInstanceDirectory: URL = AppStorageLocations.applicationSupportDirectory()
    /// UI-only Host selection; the Agent filter is owned by Core.
    var selectedHostId: String?
    var hostsLoadStatus: LoadStatus = .idle
    var hostsLoadError: AppErrorCode?
    @ObservationIgnored var hostsLoadTask: Task<Void, Never>?
    private struct DefaultHostSelectionRequest {
        let hostId: String
        let continuation: CheckedContinuation<DefaultHostSelectionResult, Never>
    }
    @ObservationIgnored private var defaultHostSelectionInFlight = false
    @ObservationIgnored private var pendingDefaultHostSelection: DefaultHostSelectionRequest?
    #if DEBUG
    @ObservationIgnored var forgetDeviceOverride: (() async throws -> Void)?
    /// Test seam: observe every action forwarded to Core, including the cold
    /// start's single `Bootstrap` and the absence of separate shell/session
    /// loads.
    @ObservationIgnored var actionObserver: ((AppAction) -> Void)?
    /// Test seam: gate or replace a fork dispatch without touching Core.
    @ObservationIgnored var forkSessionOverride: ((String, String) async -> String?)?
    /// Test seams: observe accepted default-Host intents and gate a dispatch
    /// without replacing Core's selection.
    @ObservationIgnored var defaultHostSelectionRequestObserver: ((String) -> Void)?
    @ObservationIgnored var selectDefaultHostBeforeDispatch: ((String) async -> Void)?
    /// Test seam: intercept one generation-scoped dispatch before Core sees
    /// it. Tests use it to hold an in-flight action, observe another session,
    /// or force a deterministic transport failure.
    @ObservationIgnored var beforeScopedDispatch: (@MainActor (AppAction, ScopedConversationTarget) async throws -> Void)?
    #endif

    /// UI-only conversation view state (disclosure toggles, draft text, in-flight flags).
    var openSessionTitle: String = ""
    /// Route whose composer is visible. It leads Core's open session while the
    /// replacement open is still settling, so drafts are saved to the session
    /// the user is editing rather than the lagging Core snapshot.
    var conversationRoute: SessionRef?
    var draftText: String = ""
    var selectedDelivery: AppDeliveryChoice?
    var expandedBlockIds: Set<String> = []
    /// Running-delivery preference mirrored from the active configuration.
    /// A resend is a send and must use the same policy as the composer.
    var defaultRunningDelivery: AppDeliveryChoice = .queue
    /// Sessions with an in-flight send. Keyed by session identity so one
    /// session's slow submit never disables another session's composer.
    var sendingSessionKeys: Set<String> = []
    /// Approval and question actions are keyed by item identity, not by a
    /// bridge-wide "something is in flight" flag.
    var resolvingApprovalIds: Set<String> = []
    var submittingQuestionBatchIds: Set<String> = []
    var conversationActionError: L10nKey?
    var scrollToBottomNonce: Int = 0

    @ObservationIgnored var pairingWaiters: [UUID: PairingWaiter] = [:]
    @ObservationIgnored var draftSaveTask: Task<Void, Never>?
    @ObservationIgnored var conversationLifecycleTask: Task<Void, Never>?
    @ObservationIgnored var conversationGeneration: UInt64 = 0
    @ObservationIgnored var hostMonitorTask: Task<Void, Never>?
    @ObservationIgnored var hostMonitorGeneration: UInt64 = 0
    /// Settled Core Host-probe state. Updated only after the ordered start or
    /// stop dispatch returns, so background suspension and tests can observe
    /// that the probe stopped before the assertion ends.
    @ObservationIgnored var isHostMonitorActive = false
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
        qos: .userInitiated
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

    convenience init(controller: MobileAppController) {
        self.init(controllerHandle: ControllerHandle(controller))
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
        do {
            try await dispatchRaw(action)
            lastErrorCode = nil
        } catch {
            lastErrorCode = (error as? FfiError)?.code
            throw error
        }
    }

    /// Dispatch an action only while `target` is still the open conversation
    /// at the captured open generation. Mirrors `dispatch`'s error handling;
    /// Core rejects the action with `NotOpen` if the user switched sessions or
    /// reopened the same session after the UI captured `target`.
    func dispatch(_ action: AppAction, in target: ScopedConversationTarget) async throws {
        do {
            try await dispatchScopedRaw(action, in: target)
            lastErrorCode = nil
        } catch {
            lastErrorCode = (error as? FfiError)?.code
            throw error
        }
    }

    /// Side-effect-free facts about one invitation: canonical origin, plaintext
    /// and local-network flags, and any conflict with the server this instance is
    /// bound to. Nothing is persisted and no network call happens.
    func pairingPreflight(uri: String) async throws -> InvitationPreflight {
        let controller = self.controller
        do {
            return try await Task.detached(priority: .userInitiated) {
                try controller.pairingPreflight(uri: uri)
            }.value
        } catch let error as FfiError {
            throw SessionServiceError(Self.appErrorCode(error.code))
        } catch {
            throw error
        }
    }

    /// Dispatch a best-effort action without changing the surfaced error state.
    /// Late or auxiliary reads must not leak a failure into the active action.
    func dispatchBestEffort(_ action: AppAction) async {
        try? await dispatchRaw(action)
    }

    /// Scoped best-effort dispatch: Core rejects an action whose target is no
    /// longer the open conversation, and a late failure stays off the active
    /// action's error state.
    func dispatchBestEffort(_ action: AppAction, in target: ScopedConversationTarget) async {
        try? await dispatchScopedRaw(action, in: target)
    }

    private func dispatchRaw(_ action: AppAction) async throws {
        #if DEBUG
        actionObserver?(action)
        #endif
        let controller = self.controller
        try await Task.detached(priority: .userInitiated) {
            try controller.dispatch(action: action)
        }.value
    }

    private func dispatchScopedRaw(
        _ action: AppAction,
        in target: ScopedConversationTarget
    ) async throws {
        #if DEBUG
        actionObserver?(action)
        #endif
        #if DEBUG
        if let beforeScopedDispatch {
            try await beforeScopedDispatch(action, target)
        }
        #endif
        let controller = self.controller
        try await Task.detached(priority: .userInitiated) {
            try controller.dispatchScoped(
                session: target.session,
                generation: target.generation,
                action: action
            )
        }.value
    }

    func isSending(in session: SessionRef?) -> Bool {
        guard let session else { return false }
        return isSending(hostId: session.hostId, sessionId: session.sessionId)
    }

    func isSending(hostId: String, sessionId: String) -> Bool {
        guard !hostId.isEmpty, !sessionId.isEmpty else { return false }
        return sendingSessionKeys.contains(Self.conversationScopeKey(hostId: hostId, sessionId: sessionId))
    }

    func isResolvingApproval(_ approvalId: String) -> Bool {
        resolvingApprovalIds.contains(approvalId)
    }

    func isSubmittingQuestion(_ batchId: String) -> Bool {
        submittingQuestionBatchIds.contains(batchId)
    }

    nonisolated static func conversationScopeKey(hostId: String, sessionId: String) -> String {
        "\(hostId)\u{1F}\(sessionId)"
    }

    /// Shared modern running-delivery resolution for the composer and resend.
    /// Prefer the user's configured running mode when the source advertises it,
    /// otherwise fall back to Core's projected default.
    nonisolated static func resolveRunningDelivery(
        choices: [AppDeliveryChoice],
        defaultRunningDelivery: AppDeliveryChoice,
        defaultChoice: AppDeliveryChoice?
    ) -> AppDeliveryChoice {
        if choices.contains(defaultRunningDelivery) { return defaultRunningDelivery }
        return defaultChoice ?? choices.first ?? .queue
    }

    var runningDelivery: AppDeliveryChoice {
        Self.resolveRunningDelivery(
            choices: conversation?.delivery.choices ?? [.queue],
            defaultRunningDelivery: defaultRunningDelivery,
            defaultChoice: conversation?.delivery.defaultChoice
        )
    }

    func dispatchIgnoringFailure(_ action: AppAction) {
        Task {
            _ = try? await dispatch(action)
        }
    }

    /// Serialize default-Host selection so only one Core mutation is in flight.
    /// A newer intent replaces any waiting intent; the superseded caller gets
    /// `.superseded` and therefore cannot surface a stale error.
    func selectDefaultHostCoalesced(_ hostId: String) async -> DefaultHostSelectionResult {
        #if DEBUG
        defaultHostSelectionRequestObserver?(hostId)
        #endif
        return await withCheckedContinuation { continuation in
            if let pending = pendingDefaultHostSelection {
                pendingDefaultHostSelection = nil
                pending.continuation.resume(returning: .superseded)
            }
            if defaultHostSelectionInFlight {
                pendingDefaultHostSelection = DefaultHostSelectionRequest(
                    hostId: hostId,
                    continuation: continuation
                )
            } else {
                defaultHostSelectionInFlight = true
                _ = Task {
                    await self.runDefaultHostSelection(hostId: hostId, continuation: continuation)
                }
            }
        }
    }

    private func runDefaultHostSelection(
        hostId: String,
        continuation: CheckedContinuation<DefaultHostSelectionResult, Never>
    ) async {
        var current = (hostId: hostId, continuation: continuation)
        while true {
            #if DEBUG
            if let gate = selectDefaultHostBeforeDispatch {
                await gate(current.hostId)
            }
            #endif
            let outcome: DefaultHostSelectionResult
            do {
                try await dispatch(.selectDefaultHost(hostId: current.hostId))
                refresh(.shell)
                outcome = .success
            } catch {
                let code = (error as? FfiError)?.code ?? .internal
                lastErrorCode = code
                outcome = .failure(AppStateBridge.appErrorCode(code))
            }
            if let pending = pendingDefaultHostSelection {
                pendingDefaultHostSelection = nil
                current.continuation.resume(returning: .superseded)
                current = (pending.hostId, pending.continuation)
                continue
            }
            current.continuation.resume(returning: outcome)
            defaultHostSelectionInFlight = false
            return
        }
    }

    func refreshAll() {
        apply(controller.snapshot(scope: .all))
    }

    func refresh(_ scope: StoreScope) {
        apply(controller.snapshot(scope: scope))
    }

    // MARK: - Cold-start projection

    /// A cache-first projection is available when Core's first publish carries
    /// local topology: a paired shell, cached Hosts or a remembered last session.
    /// The shell leaves the blocking restore state on this evidence instead of
    /// waiting for the authoritative network reads.
    var hasLocalShellProjection: Bool {
        guard let shell else { return false }
        return shell.auth == .paired || !shell.hosts.isEmpty || shell.lastSession != nil
    }

    /// The retained Cloud account carried by the current shell projection.
    var shellCloudAccount: CloudAccount? {
        shell?.cloud.account.map(Self.map(account:))
    }

    /// The Cloud computer directory carried by the current shell projection.
    var shellCloudHosts: [CloudDirectoryHost] {
        (shell?.cloud.directory ?? []).map(Self.map(host:))
    }

    /// True when both stores have published a projection newer than the given
    /// revisions and neither is loading a cached placeholder. Used only where
    /// the shell may block on the deterministic bootstrap branches (fixtures
    /// and a launch with no local projection at all); the cache-first live path
    /// never awaits it.
    func projectionIsSettled(shellRevision: UInt64, sessionRevision: UInt64) -> Bool {
        guard let shell,
              shell.revision > shellRevision,
              !shell.loading,
              let list = sessionList,
              list.revision > sessionRevision,
              list.displayState != .loading,
              !list.showingCached
        else { return false }
        return true
    }

    /// Bounded wait for the bootstrap branches to settle. Polls only on the
    /// paths that are allowed to block; the live cache-first path returns before
    /// this is ever called.
    func awaitProjectionSettlement(
        shellRevision: UInt64,
        sessionRevision: UInt64,
        timeout: Duration = .seconds(3)
    ) async -> Bool {
        let deadline = ContinuousClock.now + timeout
        while ContinuousClock.now < deadline {
            if projectionIsSettled(shellRevision: shellRevision, sessionRevision: sessionRevision) {
                return true
            }
            try? await Task.sleep(for: .milliseconds(5))
        }
        return projectionIsSettled(shellRevision: shellRevision, sessionRevision: sessionRevision)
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
        case .deviceQuotaExceeded: return .deviceQuotaExceeded
        case .removalReviewRequired: return .removalReviewRequired
        case .timeout: return .timeout
        case .cancelled: return .cancelled
        case .conflict, .staleCatalog: return .conflict
        case .unsupported: return .unsupportedCapability
        case .protocolIncompatible: return .protocolVersionIncompatible
        case .unauthorized, .authenticationRequired:
            return .security
        case .authorizationExpired:
            return .authorizationExpired
        case .notOpen: return .notOpen
        case .unknownScenario, .selectionRequired: return .invalidInput
        case .instanceUnavailable, .unavailable: return .unavailable
        case .approvalDigestMismatch: return .staleApproval
        case .payloadTooLarge: return .invalidInput
        case .rateLimited: return .quotaExhausted
        case .unknownResult: return .timeout
        case .channelMismatch: return .hostOffline
        // Standalone transport and invitation outcomes keep their own shell
        // cases so the pairing flow can give actionable guidance.
        case .tlsUntrusted: return .tlsUntrusted
        case .localNetworkDenied: return .localNetworkDenied
        case .serverMismatch: return .serverMismatch
        case .invitationExpired: return .invitationExpired
        case .invitationInvalid: return .invalidInvitation
        case .insecureDowngrade: return .insecureDowngrade
        case .hostRejected, .internal, .other:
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

    nonisolated static func attachmentErrorKey(for error: AppError?) -> L10nKey? {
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

    private func applyConversation(_ value: ConversationSnapshot) {
        guard value.revision >= (conversation?.revision ?? 0) else { return }
        let becameLive = conversation?.availability != .live && value.availability == .live
        conversation = value
        if becameLive { conversationActionError = nil }
        if !value.running
            && value.preview.blocks.isEmpty
            && value.preview.tools.isEmpty
            && !value.preview.incomplete
            && !live.isEmpty {
            live.reset()
        } else {
            if live.isEmpty && (!value.preview.blocks.isEmpty || value.preview.incomplete) {
                live.attemptId = value.preview.attemptId
                live.blocks = value.preview.blocks.map { block in
                    LiveReplyState.Block(
                        blockId: block.blockId,
                        reasoning: block.kind == .reasoning,
                        text: block.text
                    )
                }
                live.incomplete = value.preview.incomplete
            }
            if live.attemptId == nil && !value.preview.tools.isEmpty {
                live.attemptId = value.preview.attemptId
            }
            // Keep live.tools aligned with Core's single source of truth so it never drifts.
            live.tools = value.preview.tools
        }
    }

    private func applyShell(_ value: ShellSnapshot) {
        guard value.revision >= (shell?.revision ?? 0) else { return }
        shell = value
        publishAccessIfChanged(value.access)
        publishAuthIfChanged(value.auth)
        publishHostAuthorityLossIfNeeded()
    }

    func apply(_ snapshot: StoreSnapshot) {
        switch snapshot {
        case let .shell(value):
            applyShell(value)
        case let .sessionList(value):
            if value.revision >= (sessionList?.revision ?? 0) { sessionList = value }
        case let .conversation(value):
            applyConversation(value)
        case let .sessionManagement(value):
            if value.revision >= (sessionManagement?.revision ?? 0) { sessionManagement = value }
        case let .attachments(value):
            if value.revision >= (attachments?.revision ?? 0) { attachments = value }
        case let .diagnostics(value):
            if value.revision >= (diagnostics?.revision ?? 0) { diagnostics = value }
        case let .all(value):
            applyShell(value.shell)
            if value.sessionList.revision >= (sessionList?.revision ?? 0) { sessionList = value.sessionList }
            applyConversation(value.conversation)
            if value.sessionManagement.revision >= (sessionManagement?.revision ?? 0) {
                sessionManagement = value.sessionManagement
            }
            if value.attachments.revision >= (attachments?.revision ?? 0) { attachments = value.attachments }
            if value.diagnostics.revision >= (diagnostics?.revision ?? 0) { diagnostics = value.diagnostics }
        }
        if let shell {
            resolvePairingWaiters(shell.pairing)
        }
        onProjectionChanged?()
    }

    private func publishAccessIfChanged(_ access: AccessState) {
        guard access != lastAccessState else { return }
        lastAccessState = access
        onAccessStateChanged?(access)
    }

    private func publishAuthIfChanged(_ auth: AuthState) {
        guard let previous = lastAuthState else {
            lastAuthState = auth
            return
        }
        guard auth != previous else { return }
        lastAuthState = auth
        onAuthStateChanged?(auth)
    }

    private func publishHostAuthorityLossIfNeeded() {
        let terminal = Set((shell?.hosts ?? []).compactMap { $0.authorityLost ? $0.hostId : nil })
        defer {
            terminalAuthorityHosts = terminal
            hasTerminalAuthorityBaseline = true
        }
        guard hasTerminalAuthorityBaseline,
              !terminal.subtracting(terminalAuthorityHosts).isEmpty
        else { return }
        onHostAuthorityLost?()
    }

    func resetLivePreview() {
        live.reset()
    }

    private func matchesOpenSession(_ session: SessionRef) -> Bool {
        session.hostId == openHostId && session.sessionId == openSessionId
    }

    func apply(_ delta: LiveDelta) {
        switch delta {
        case let .textDelta(session, attemptId, blockId, chunk, replace, incomplete):
            guard matchesOpenSession(session) else { return }
            applyText(attemptId: attemptId, blockId: blockId, chunk: chunk, replace: replace, incomplete: incomplete, reasoning: false)
        case let .reasoningDelta(session, attemptId, blockId, chunk, replace, incomplete):
            guard matchesOpenSession(session) else { return }
            applyText(attemptId: attemptId, blockId: blockId, chunk: chunk, replace: replace, incomplete: incomplete, reasoning: true)
        case let .toolDelta(session, attemptId, callId, name, summary, state, progress, failureCode):
            guard matchesOpenSession(session) else { return }
            if let attemptId, live.attemptId != attemptId {
                live.reset()
                live.attemptId = attemptId
            }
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
        case let .messageCommitted(session, item):
            guard matchesOpenSession(session) else { return }
            let committedCallIds = Set(item.blocks.compactMap { block -> String? in
                if case .tool(let callId, _, _, _, _, _, _, _) = block.payload, !callId.isEmpty {
                    return callId
                }
                return nil
            })
            if !committedCallIds.isEmpty {
                live.tools.removeAll { committedCallIds.contains($0.callId) }
            }
        case let .previewCleared(session):
            guard matchesOpenSession(session) else { return }
            live.reset()
        default:
            break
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
        if let index = live.blocks.firstIndex(where: { $0.blockId == blockId && $0.reasoning == reasoning }) {
            live.blocks[index].text = replace ? chunk : live.blocks[index].text + chunk
        } else {
            live.blocks.append(LiveReplyState.Block(blockId: blockId, reasoning: reasoning, text: chunk))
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
