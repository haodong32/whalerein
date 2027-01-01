// Native new-conversation sheet: Agent picker (Multi-Agent only) and a vertical
// directory list. Cancel/Create live in the navigation bar; there is no sticky
// bottom bar, no Advanced section, and no duplicate quick-create path.
//
// The Agent and directory sections live in `SessionCreateAgentSectionView` and
// `SessionCreateDirectorySectionView`, the confirmation action in
// `SessionCreateSubmitButtonView`, and every seeding/validation/submission
// decision in `Presentation/SessionCreatePresentation.swift`.

import SwiftUI
import WhaleReinMobile

/// A reference token so an in-flight create can be invalidated when the sheet
/// is cancelled or interactively dismissed, even after SwiftUI destroys the
/// view's state.
final class SessionCreateSubmissionToken {
    private(set) var isCancelled = false

    func cancel() {
        isCancelled = true
    }
}

/// The runtime activation a create sheet was opened under. A completion may
/// navigate or surface a retained-result notice only while this snapshot still
/// matches the live runtime and the runtime is still an active pair.
struct SessionCreateLifecycle: Equatable, Sendable {
    let activationGeneration: UInt64
    let lifecycleEpoch: UInt64
}

struct SessionCreateView: View {
    @Environment(\.dismiss) var dismiss

    /// Folder choice for the sheet; also the type `directory` holds.
    typealias DirectoryChoice = SessionCreateDirectoryChoice
    typealias AgentOption = SessionCreateAgentOption

    let hostId: String
    let bridge: AppStateBridge?
    /// Open the confirmed created session by identity; Core resolves its
    /// inventory row even when the visible list filters would hide it.
    let openConversation: (String, String) -> Void
    /// Report a confirmed create whose sheet is gone so the root can show a
    /// one-time retained-session notice instead of navigating unexpectedly.
    var onRetainedResult: ((String, String) -> Void)?
    /// Snapshot captured when this sheet was created; completions are dropped
    /// after an identity transition or runtime replacement.
    var lifecycle: SessionCreateLifecycle?
    /// Runtime-side validator for `lifecycle` (generation/epoch still match and
    /// the shell is still paired and not access-blocked).
    var lifecycleIsCurrent: ((SessionCreateLifecycle) -> Bool)?

    @State var agentId: String?
    @State var directory: SessionCreateDirectoryChoice
    @State var showsCustomPath = false
    @State var draftPath = ""
    @State var showsPathRequired = false
    @State var isSubmitting = false
    @State var errorKey: L10nKey?
    @State var submission = SessionCreateSubmissionToken()
    @State var presentationDetent: PresentationDetent
    #if DEBUG
    var createOverride: ((String, SessionCreateRequest) async -> String?)?
    #endif

    init(
        hostId: String,
        initialAgentId: String? = nil,
        initialCwd: String? = nil,
        bridge: AppStateBridge?,
        openConversation: @escaping (String, String) -> Void,
        onRetainedResult: ((String, String) -> Void)? = nil,
        lifecycle: SessionCreateLifecycle? = nil,
        lifecycleIsCurrent: ((SessionCreateLifecycle) -> Bool)? = nil
    ) {
        self.hostId = hostId
        self.bridge = bridge
        self.openConversation = openConversation
        self.onRetainedResult = onRetainedResult
        self.lifecycle = lifecycle
        self.lifecycleIsCurrent = lifecycleIsCurrent

        let onlineIds = Self.onlineAgentIds(bridge: bridge, hostId: hostId)
        // Core owns the remembered create choice per instance and Host. A sheet
        // opened for another Host, or one whose list has not loaded yet, gets
        // no memory and falls back to the Agent heuristics below.
        let rememberedAgent = bridge?.createAgentId(for: hostId)
        let resolved = Self.resolveAgentId(
            selected: bridge?.sessionHostId == hostId ? bridge?.agentFilter : nil,
            initial: initialAgentId ?? rememberedAgent,
            onlineAgentIds: onlineIds
        )
        _agentId = State(initialValue: resolved)

        let recentCwds = bridge?
            .recentWorkspaces(for: hostId, prioritizing: resolved)
            .map(\.cwd) ?? []
        _directory = State(
            initialValue: SessionCreatePresentation.resolveDirectory(
                initialCwd: initialCwd,
                rememberedCwd: bridge?.createCwd(for: hostId),
                rememberedAgentDefault: bridge?.createCwdExplicitDefault(for: hostId) ?? false,
                recentCwds: recentCwds
            )
        )
        let options = SessionCreatePresentation.agentOptions(bridge: bridge, hostId: hostId)
        _presentationDetent = State(
            initialValue: SessionCreatePresentation.showsAgentSection(options) ? .large : .medium
        )
    }

    var body: some View {
        NavigationStack {
            Form {
                if showsAgentSection {
                    SessionCreateAgentSectionView(
                        options: agentOptions,
                        selectedAgentId: effectiveAgentId,
                        onSelect: { agentId = $0 }
                    )
                }
                SessionCreateDirectorySectionView(
                    workspaces: recentWorkspaces,
                    directory: directory,
                    bridge: bridge,
                    hostId: hostId,
                    isHostOnline: SessionCreatePresentation.directoryBrowseMode(
                        bridge: bridge,
                        hostId: hostId
                    ) == .remoteBrowser,
                    onSelectRecent: { directory = .recent($0) },
                    onSelectAgentDefault: { directory = .agentDefault },
                    onOpenCustomPath: openCustomPath,
                    onOpenRemoteBrowser: { presentationDetent = .large },
                    onApplyRemoteDirectory: { path in
                        directory = SessionCreatePresentation.directoryChoice(forPath: path, recentWorkspaces: recentWorkspaces)
                        showsPathRequired = false
                    }
                )
            }
            .navigationTitle(L10nKey.sessionsCreateTitle.key)
            .inlineNavigationTitle()
            .navigationSubtitleIfPresent(agentSubtitle)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(L10nKey.commonCancel.key) {
                        submission.cancel()
                        dismiss()
                    }
                }
                ToolbarItem(placement: .confirmationAction) {
                    SessionCreateSubmitButtonView(
                        isSubmitting: isSubmitting,
                        canSubmit: canSubmit
                    ) {
                        Task { await submit() }
                    }
                }
            }
            .task { await loadSupportIfNeeded() }
            .alert(
                Text(L10nKey.sessionsCreateErrorTitle.key),
                isPresented: Binding(
                    get: { errorKey != nil },
                    set: { if !$0 { errorKey = nil } }
                )
            ) {
                Button(L10nKey.commonDone.key, role: .cancel) {}
            } message: {
                Text(errorKey?.key ?? L10nKey.errorInternal.key)
            }
            .presentationDetents([.medium, .large], selection: $presentationDetent)
            .presentationDragIndicator(.visible)
            .onDisappear { submission.cancel() }
            .sheet(isPresented: $showsCustomPath) {
                SessionCreateCustomPathSheetView(
                    draftPath: $draftPath,
                    showsPathRequired: $showsPathRequired,
                    onApply: applyCustomPath
                )
            }
        }
    }

    // MARK: - Derived selection

    var agentOptions: [SessionCreateAgentOption] {
        SessionCreatePresentation.agentOptions(bridge: bridge, hostId: hostId)
    }

    var effectiveAgentId: String? {
        SessionCreatePresentation.effectiveAgentId(selected: agentId, options: agentOptions)
    }

    /// Hidden only when the Host exposes exactly one, online Agent.
    var showsAgentSection: Bool {
        SessionCreatePresentation.showsAgentSection(agentOptions)
    }

    var agentSubtitle: String? {
        SessionCreatePresentation.agentSubtitle(
            options: agentOptions,
            hostName: bridge?.host(hostId)?.displayName
        )
    }

    var recentWorkspaces: [WorkspaceSummaryView] {
        guard let bridge else { return [] }
        return bridge.recentWorkspaces(for: hostId, prioritizing: effectiveAgentId)
    }

    var canSubmit: Bool {
        SessionCreatePresentation.canSubmit(
            isSubmitting: isSubmitting,
            bridge: bridge,
            hostId: hostId,
            effectiveAgentId: effectiveAgentId,
            directory: directory
        )
    }

    // MARK: - Custom path

    func openCustomPath() {
        draftPath = SessionCreatePresentation.customPathSeed(
            directory: directory,
            suggestedCwd: bridge?.suggestedCreateCwd(for: hostId)
        )
        showsPathRequired = false
        showsCustomPath = true
    }

    func applyCustomPath() {
        guard let trimmed = SessionCreatePresentation.appliedCustomPath(draftPath) else {
            showsPathRequired = true
            return
        }
        directory = SessionCreatePresentation.directoryChoice(forPath: trimmed, recentWorkspaces: recentWorkspaces)
        showsPathRequired = false
        showsCustomPath = false
    }

    // MARK: - Loading and submission

    func loadSupportIfNeeded() async {
        guard let bridge else { return }
        await SessionCreatePresentation.loadCreateSupport(bridge: bridge, hostId: hostId)
        agentId = SessionCreatePresentation.seededAgentId(
            current: agentId,
            bridge: bridge,
            hostId: hostId
        )
    }

    func submit() async {
        guard let agentId = effectiveAgentId, canSubmit else { return }
        let token = submission
        isSubmitting = true
        errorKey = nil
        defer { isSubmitting = false }
        var job = SessionCreateSubmission(
            bridge: bridge,
            hostId: hostId,
            lifecycle: lifecycle,
            lifecycleIsCurrent: lifecycleIsCurrent
        )
        #if DEBUG
        job.createOverride = createOverride
        #endif
        let outcome = await job.submit(agentId: agentId, directory: directory, token: token)
        switch outcome {
        case .confirmed(let sessionId):
            openConversation(hostId, sessionId)
            dismiss()
        case .retained(let sessionId):
            onRetainedResult?(hostId, sessionId)
        case .failure(let key):
            errorKey = key
        case .cancelled:
            break
        }
    }

    // MARK: - Static seams reused by tests and the initializer

    static func onlineAgentIds(bridge: AppStateBridge?, hostId: String) -> [String] {
        SessionCreatePresentation.onlineAgentIds(bridge: bridge, hostId: hostId)
    }

    static func resolveAgentId(selected: String?, initial: String?, onlineAgentIds: [String]) -> String? {
        SessionCreatePresentation.resolveAgentId(selected: selected, initial: initial, onlineAgentIds: onlineAgentIds)
    }
}
