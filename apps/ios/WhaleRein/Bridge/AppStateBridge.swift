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

/// One-shot UI cue carried from a notification tap so an actionable approval
/// or question sheet opens immediately once the conversation loads.
struct PendingSessionFocus: Equatable, Sendable {
    enum Target: Equatable, Sendable {
        case approval(String? = nil)
        case question(String? = nil)
        /// Open whichever actionable approval or question batch the target
        /// conversation loads first (approvals win, then questions). Used by the
        /// conversation "next review" capsule, which knows a session needs the
        /// user but not which item kind is pending.
        case anyPending
    }

    let hostId: String
    let sessionId: String
    let target: Target
    let nonce: UInt64
}

enum DefaultHostSelectionResult {
    case success
    case failure(ErrorCode)
    case superseded
}

/// One-shot waiter for a pushed projection.
///
/// The push that satisfies `predicate` resumes it; so do cancellation and the
/// bounded timeout, so a caller can never spin and a replaced bridge can never
/// strand it. Only touched from the main actor.
@MainActor
private final class ProjectionWaiter {
    let predicate: @MainActor () -> Bool
    private var continuation: CheckedContinuation<Bool, Never>?
    private(set) var isResumed = false
    var timeoutTask: Task<Void, Never>?

    init(predicate: @escaping @MainActor () -> Bool) {
        self.predicate = predicate
    }

    func install(_ continuation: CheckedContinuation<Bool, Never>) {
        self.continuation = continuation
    }

    @discardableResult
    func resume(_ satisfied: Bool) -> Bool {
        guard !isResumed, let continuation else { return false }
        isResumed = true
        self.continuation = nil
        timeoutTask?.cancel()
        timeoutTask = nil
        continuation.resume(returning: satisfied)
        return true
    }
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
    /// Core's remote Host browser page. Kept after close so the create sheet can
    /// read the applied directory, exactly like `StoreScope::RemoteBrowser`.
    private(set) var remoteBrowser: RemoteBrowserSnapshot?
    /// One-shot arm flag for the picker browser's `ApplySelection`. Core's apply
    /// closes the page, so a duplicate activation for the same opened browser
    /// would read a closed page and replace the draft's remote references with
    /// an empty selection. Armed when the picker opens the browser; consumed by
    /// the first apply and left unarmed until the next open.
    @ObservationIgnored var remoteBrowserApplyArmed = true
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
    /// Called after every published store snapshot. The shell uses it to
    /// reconcile the root and the Cloud projection with Core's pushed state
    /// instead of polling or re-issuing a read.
    @ObservationIgnored var onProjectionChanged: (() -> Void)?
    /// One-shot waits resumed by the next pushed projection that satisfies their
    /// predicate. This is the shell's only post-dispatch synchronization.
    @ObservationIgnored private var projectionWaiters: [UInt64: ProjectionWaiter] = [:]
    @ObservationIgnored private var nextProjectionWaiterId: UInt64 = 0
    /// Called once after the user submits an instruction to the Agent. The
    /// notification runtime uses it to offer the one-time permission prompt from
    /// a real user action instead of nagging on cold launch.
    @ObservationIgnored var onInstructionSent: (() -> Void)?

    /// Shell-owned per-instance directory (`AppInstance.shellDirectory`) for
    /// staged attachment downloads. It is deliberately outside Core's exclusive
    /// instance `data_dir`, so this name must not be read as a Core path: Core
    /// only writes the destination paths the shell hands it.
    var shellInstanceDirectory: URL = AppStorageLocations.applicationSupportDirectory()
    /// UI-only Host selection; the Agent filter is owned by Core.
    var selectedHostId: String?
    var hostsLoadStatus: LoadStatus = .idle
    var hostsLoadError: ErrorCode?
    @ObservationIgnored var hostsLoadTask: Task<Void, Never>?
    private struct DefaultHostSelectionRequest {
        let hostId: String
        let continuation: CheckedContinuation<DefaultHostSelectionResult, Never>
    }
    @ObservationIgnored private var defaultHostSelectionInFlight = false
    @ObservationIgnored private var pendingDefaultHostSelection: DefaultHostSelectionRequest?
    /// Ordered serialization queues and monotonic epochs for composer
    /// completion and remote-browser intents so rapid cursor/search updates
    /// coalesce latest-wins, `open`/`apply` serialize with in-flight work, and
    /// superseded `dismiss`/`close` intents are dropped.
    enum ComposerCompletionOp {
        case cursor(text: String, cursor: UInt32)
        case apply(itemId: String)
        case dismiss(epoch: UInt64)
    }

    enum RemoteBrowserOp {
        case open(
            hostId: String,
            mode: AppRemoteBrowserMode,
            initialPath: String?,
            workspacePath: String?,
            initialSelectedPaths: [String]
        )
        case search(query: String)
        case applySelection(CheckedContinuation<Void, Never>)
        case close(epoch: UInt64)
    }

    @ObservationIgnored var composerCompletionEpoch: UInt64 = 0
    @ObservationIgnored var pendingComposerCompletionOps: [ComposerCompletionOp] = []
    @ObservationIgnored var composerCompletionDrainTask: Task<Void, Never>?
    @ObservationIgnored var remoteBrowserEpoch: UInt64 = 0
    @ObservationIgnored var pendingRemoteBrowserOps: [RemoteBrowserOp] = []
    @ObservationIgnored var remoteBrowserDrainTask: Task<Void, Never>?
    #if DEBUG
    /// Test seam: observe every action forwarded to Core, including the cold
    /// start's single `Bootstrap` and the absence of separate shell/session
    /// loads.
    @ObservationIgnored var actionObserver: ((AppAction) -> Void)?
    /// Test seam: gate, fail, or short-circuit any dispatched `AppAction`
    /// (unscoped or scoped). Return `true` when the test handled the action
    /// itself; return `false` to forward to Core after any gating/delay.
    @ObservationIgnored var dispatchInterceptor: (@MainActor (AppAction, ScopedConversationTarget?) async throws -> Bool)?
    /// Test seam: observe accepted default-Host selection intents before coalescing.
    @ObservationIgnored var defaultHostSelectionRequestObserver: ((String) -> Void)?
    /// Scripted Cloud projection published in place of `shell.cloud` in tests and snapshots.
    @ObservationIgnored var cloudProjectionOverride: (() -> CloudSnapshot?)?
    #endif

    /// UI-only conversation view state (disclosure toggles, draft text, in-flight flags).
    var openSessionTitle: String = ""
    /// Route whose composer is visible. It leads Core's open session while the
    /// replacement open is still settling, so drafts are saved to the session
    /// the user is editing rather than the lagging Core snapshot.
    var conversationRoute: SessionRef?
    var draftText: String = ""
    /// One-shot UTF-16 caret position set when Core rewrites `draftText`
    /// (completion commit or folder drill-down), consumed by `ComposerTextView`.
    var pendingDraftCursorUTF16: Int? = nil
    var expandedBlockIds: Set<String> = []
    /// Sessions with an in-flight send. Keyed by session identity so one
    /// session's slow submit never disables another session's composer.
    var sendingSessionKeys: Set<String> = []
    /// Approval and question actions are keyed by item identity, not by a
    /// bridge-wide "something is in flight" flag.
    var resolvingApprovalIds: Set<String> = []
    var submittingQuestionBatchIds: Set<String> = []
    var conversationActionError: L10nKey?
    var scrollToBottomNonce: Int = 0
    /// One-shot focus cue from an action notification tap. Cleared on
    /// consumption, conversation close/switch, or once the conversation settles
    /// with no matching actionable item.
    var pendingSessionFocus: PendingSessionFocus?
    @ObservationIgnored private var pendingSessionFocusNonce: UInt64 = 0

    func setPendingSessionFocus(
        hostId: String,
        sessionId: String,
        focus: AppRuntime.SessionFocus?
    ) {
        let target: PendingSessionFocus.Target? = switch focus {
        case let .approval(id):
            .approval(id)
        case let .question(id):
            .question(id)
        case .latest, nil:
            nil
        }
        guard let target else {
            pendingSessionFocus = nil
            return
        }
        pendingSessionFocusNonce &+= 1
        pendingSessionFocus = PendingSessionFocus(
            hostId: hostId,
            sessionId: sessionId,
            target: target,
            nonce: pendingSessionFocusNonce
        )
    }

    /// Queue an explicit focus target. The "next review" capsule uses this to
    /// ask for the first actionable approval or question of the target session.
    func setPendingSessionFocus(
        hostId: String,
        sessionId: String,
        target: PendingSessionFocus.Target
    ) {
        pendingSessionFocusNonce &+= 1
        pendingSessionFocus = PendingSessionFocus(
            hostId: hostId,
            sessionId: sessionId,
            target: target,
            nonce: pendingSessionFocusNonce
        )
    }

    func clearPendingSessionFocus() {
        pendingSessionFocus = nil
    }

    func isPendingFocusSettled(
        hostId: String,
        sessionId: String,
        target: PendingSessionFocus.Target
    ) -> Bool {
        guard let conversation,
              conversation.session?.hostId == hostId,
              conversation.session?.sessionId == sessionId
        else { return false }
        if conversation.status == .failed {
            return true
        }
        guard conversation.status == .ready else { return false }
        switch conversation.availability {
        case .hostOffline, .agentOffline, .unavailable, .sessionDeleted:
            return true
        case .reconnecting:
            return false
        case .live:
            guard !conversation.history.cached else { return false }
            switch target {
            case .approval:
                return conversation.approvalsLoaded
            case .question:
                return conversation.questions.freshness != .loading
            case .anyPending:
                // Wait for both pending-input reads: an approval that has not
                // loaded yet must not make the cue look settled.
                return conversation.approvalsLoaded
                    && conversation.questions.freshness != .loading
            }
        }
    }

    func clearStalePendingFocusIfSettled(hostId: String, sessionId: String) {
        guard let focus = pendingSessionFocus,
              focus.hostId == hostId,
              focus.sessionId == sessionId,
              let conversation,
              isPendingFocusSettled(hostId: hostId, sessionId: sessionId, target: focus.target)
        else { return }
        switch focus.target {
        case let .approval(requestedID):
            let hasMatch = conversation.approvals.contains { approval in
                approval.actionable && (requestedID == nil || approval.approvalId == requestedID)
            }
            if !hasMatch { pendingSessionFocus = nil }
        case let .question(requestedID):
            let hasMatch = conversation.questions.batches.contains { batch in
                batch.answerable && !batch.contentUnavailable
                    && (requestedID == nil || batch.batchId == requestedID)
            }
            if !hasMatch { pendingSessionFocus = nil }
        case .anyPending:
            let hasApproval = conversation.approvals.contains { $0.actionable }
            let hasQuestion = conversation.questions.batches.contains { batch in
                batch.answerable && !batch.contentUnavailable
            }
            if !hasApproval && !hasQuestion { pendingSessionFocus = nil }
        }
    }

    @ObservationIgnored var draftSaveTask: Task<Void, Never>?
    @ObservationIgnored var conversationLifecycleTask: Task<Void, Never>?
    @ObservationIgnored var conversationGeneration: UInt64 = 0
    /// Monotonic token for "which lifecycle action is the newest". Every open,
    /// close, pause and reconnect bumps it, so a finishing open can tell whether
    /// it still owns `conversationLifecycleTask` without confusing itself with
    /// Core's open generation (which pause and reconnect deliberately keep).
    @ObservationIgnored var lifecycleEpoch: UInt64 = 0
    @ObservationIgnored var hostMonitorTask: Task<Void, Never>?
    @ObservationIgnored var hostMonitorGeneration: UInt64 = 0
    /// Settled Core Host-probe state. Updated only after the ordered start or
    /// stop dispatch returns, so background suspension and tests can observe
    /// that the probe stopped before the assertion ends.
    @ObservationIgnored var isHostMonitorActive = false
    @ObservationIgnored var inFlightModelLoadKey: String?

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
        attachmentCacheDir: URL? = nil,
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
                            platformTrust: nil,
                            attachmentCacheDir: attachmentCacheDir?.path
                        )
                        return ControllerHandle(controller)
                    })
                }
            }
            return AppStateBridge(controllerHandle: handle)
        } catch let error as FfiError {
            throw ShellError(error.code)
        }
    }

    static func scenario(_ id: String) throws -> AppStateBridge {
        AppStateBridge(controller: try MobileAppController.scenario(scenarioId: id))
    }

    /// Debug UI fixture: a scenario whose attachment downloads materialize PNG
    /// bytes into the supplied purgeable cache directory, so the production
    /// ensure -> hydrate -> render path runs without a Host.
    static func scenario(_ id: String, attachmentCacheDirectory: URL) throws -> AppStateBridge {
        AppStateBridge(
            controller: try MobileAppController.scenarioWithAttachmentCache(
                scenarioId: id,
                attachmentCacheDir: attachmentCacheDirectory.path
            )
        )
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
            throw ShellError(error.code)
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

    /// Scoped best-effort dispatch that reports whether Core accepted the
    /// action against the captured open generation without mutating
    /// `lastErrorCode` on a stale rejection.
    func dispatchBestEffortAccepted(
        _ action: AppAction,
        in target: ScopedConversationTarget
    ) async -> Bool {
        do {
            try await dispatchScopedRaw(action, in: target)
            return true
        } catch {
            return false
        }
    }

    private func dispatchRaw(_ action: AppAction) async throws {
        #if DEBUG
        actionObserver?(action)
        if let dispatchInterceptor, try await dispatchInterceptor(action, nil) {
            return
        }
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
        if let dispatchInterceptor, try await dispatchInterceptor(action, target) {
            return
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

    /// Forward the shell-owned running-delivery preference into Core.
    ///
    /// The shell reads the preference from its own configuration; Core never
    /// reads it. Core projects the effective running/idle choices into
    /// `conversation.delivery`, so the shell has no second rule to keep.
    func setDefaultRunningDelivery(_ delivery: AppDeliveryChoice) async {
        await dispatchBestEffort(.setDefaultRunningDelivery(delivery: delivery))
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
            let outcome: DefaultHostSelectionResult
            do {
                try await dispatch(.selectDefaultHost(hostId: current.hostId))
                outcome = .success
            } catch {
                let code = (error as? FfiError)?.code ?? .internal
                lastErrorCode = code
                outcome = .failure(code)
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

    /// Synchronous re-read of one Core store.
    ///
    /// The shell no longer re-reads after a dispatch: every pushed snapshot is
    /// applied before the dispatch returns, and callers render the next push.
    /// This remains only for the open-generation capture a scoped action must
    /// make before it dispatches, and for the attachment view that still
    /// re-projects its transfer list (owned by the transcript/attachment
    /// refactor).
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
    var shellCloudAccount: CloudAccountProfile? {
        shell?.cloud.account
    }

    /// The Cloud computer directory carried by the current shell projection.
    var shellCloudHosts: [CloudDirectoryHostEntry] {
        shell?.cloud.directory ?? []
    }

    /// True when both stores have published a projection newer than the given
    /// revisions and neither is loading a cached placeholder. Used only where
    /// the shell may block on the deterministic bootstrap branches (fixtures).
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

    /// One-shot wait for a published projection that satisfies `predicate`.
    ///
    /// This is the push-driven replacement for re-reading a store: the waiter
    /// is resumed by the projection push itself, never by a poll. Cancellation
    /// and `timeout` resolve it with `false`, so a caller whose activation or
    /// runtime was replaced cannot spin or hang when its bridge stops
    /// publishing.
    func waitForPushedProjection(
        timeout: Duration = .seconds(3),
        _ predicate: @escaping @MainActor () -> Bool
    ) async -> Bool {
        if predicate() { return true }
        let waiter = ProjectionWaiter(predicate: predicate)
        let waiterId = nextProjectionWaiterId
        nextProjectionWaiterId &+= 1
        projectionWaiters[waiterId] = waiter
        return await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                if Task.isCancelled {
                    projectionWaiters[waiterId] = nil
                    continuation.resume(returning: false)
                    return
                }
                waiter.install(continuation)
                // The timeout owns the waiter strongly: a replaced runtime can
                // drop the last bridge reference while a caller still waits, so
                // the wait must settle without the bridge too.
                waiter.timeoutTask = Task { @MainActor [weak self, waiter] in
                    try? await Task.sleep(for: timeout)
                    guard !Task.isCancelled else { return }
                    self?.projectionWaiters[waiterId] = nil
                    waiter.resume(false)
                }
            }
        } onCancel: {
            Task { @MainActor [weak self, waiter] in
                self?.projectionWaiters[waiterId] = nil
                waiter.resume(false)
            }
        }
    }

    /// Wait for the bootstrap branches to settle on a pushed projection.
    func waitForProjectionSettlement(
        shellRevision: UInt64,
        sessionRevision: UInt64,
        timeout: Duration = .seconds(3)
    ) async -> Bool {
        await waitForPushedProjection(timeout: timeout) { [weak self] in
            self?.projectionIsSettled(
                shellRevision: shellRevision,
                sessionRevision: sessionRevision
            ) ?? false
        }
    }

    /// Resume every waiter whose predicate the newly applied projection
    /// satisfies. Called after a snapshot is applied, never from a timer.
    private func resolveProjectionWaiters() {
        guard !projectionWaiters.isEmpty else { return }
        let satisfied = projectionWaiters.compactMap { id, waiter in
            waiter.predicate() ? id : nil
        }
        for id in satisfied {
            projectionWaiters.removeValue(forKey: id)?.resume(true)
        }
    }

    func readDraft(hostId: String, sessionId: String) throws -> String? {
        try controller.readDraft(hostId: hostId, sessionId: sessionId)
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
        let previous = conversation
        let becameLive = previous?.availability != .live && value.availability == .live
        conversation = value
        if previous == nil, draftText.isEmpty, let initialDraft = value.draft, !initialDraft.isEmpty {
            draftText = initialDraft
        } else if previous?.completion != nil,
                  value.completion == nil,
                  value.draft != previous?.draft {
            draftText = value.draft ?? ""
            // Core rewrites the draft and the caret together when a completion
            // is committed. Apply the caret in the same pass as the text: the
            // caller's post-dispatch sync runs after this snapshot already
            // rewrote `draftText`, so its "text changed" guard never fires and
            // the caret would be dropped, leaving the editor at the end.
            pendingDraftCursorUTF16 = value.draftCursorUtf16.map(Int.init)
        }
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
        case let .remoteBrowser(value):
            if value.revision >= (remoteBrowser?.revision ?? 0) { remoteBrowser = value }
        case let .all(value):
            applyShell(value.shell)
            if value.sessionList.revision >= (sessionList?.revision ?? 0) { sessionList = value.sessionList }
            applyConversation(value.conversation)
            if value.sessionManagement.revision >= (sessionManagement?.revision ?? 0) {
                sessionManagement = value.sessionManagement
            }
            if value.attachments.revision >= (attachments?.revision ?? 0) { attachments = value.attachments }
            if value.diagnostics.revision >= (diagnostics?.revision ?? 0) { diagnostics = value.diagnostics }
            if value.remoteBrowser.revision >= (remoteBrowser?.revision ?? 0) {
                remoteBrowser = value.remoteBrowser
            }
        }
        onProjectionChanged?()
        resolveProjectionWaiters()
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
                if case .tool(let callId, _, _, _, _, _, _, _, _) = block.payload, !callId.isEmpty {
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
