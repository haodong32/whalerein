// Native new-conversation sheet: Agent picker (Multi-Agent only) and a vertical
// directory list. Cancel/Create live in the navigation bar; there is no sticky
// bottom bar, no Advanced section, and no duplicate quick-create path.
//
// Sections and submission live in `SessionCreateView+AgentSection.swift`,
// `+DirectorySection.swift`, and `+Submit.swift` to keep the file thin.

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
    @State var directory: DirectoryChoice
    @State var showsCustomPath = false
    @State var draftPath = ""
    @State var showsPathRequired = false
    @State var isSubmitting = false
    @State var errorKey: L10nKey?
    @State var submission = SessionCreateSubmissionToken()
    #if DEBUG
    var createOverride: ((String, SessionCreateRequest) async -> String?)?
    #endif
    @FocusState var customPathFocused: Bool

    enum DirectoryChoice: Equatable {
        case recent(String)
        case agentDefault
        case custom(String)
    }

    struct AgentOption: Identifiable, Equatable {
        let id: String
        let name: String
        let isOnline: Bool
    }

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
            initialValue: Self.resolveDirectory(
                initialCwd: initialCwd,
                rememberedCwd: bridge?.createCwd(for: hostId),
                rememberedAgentDefault: bridge?.createCwdExplicitDefault(for: hostId) ?? false,
                recentCwds: recentCwds
            )
        )
    }

    var body: some View {
        NavigationStack {
            Form {
                if showsAgentSection {
                    agentSection
                }
                directorySection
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
                    Button {
                        Task { await submit() }
                    } label: {
                        if isSubmitting {
                            ProgressView()
                                .controlSize(.small)
                        } else {
                            Text(L10nKey.sessionsCreateAction.key)
                                .fontWeight(.semibold)
                        }
                    }
                    .disabled(!canSubmit)
                    .accessibilityIdentifier("create.submit")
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
            .presentationDetents([.medium, .large])
            .presentationDragIndicator(.visible)
            .onDisappear { submission.cancel() }
            .sheet(isPresented: $showsCustomPath) {
                customPathSheet
            }
        }
    }

    /// Seed the create sheet's directory choice.
    ///
    /// An explicit folder context (a project drill-down) still wins; otherwise
    /// a remembered "Use Agent default" choice selects the Agent default row,
    /// then the remembered/suggested folder, then the recent-workspace list.
    /// This is a UI-only preference order over Core's projection.
    static func resolveDirectory(
        initialCwd: String?,
        rememberedCwd: String?,
        rememberedAgentDefault: Bool,
        recentCwds: [String]
    ) -> DirectoryChoice {
        if let initialCwd, !initialCwd.isEmpty {
            return recentCwds.contains(initialCwd) ? .recent(initialCwd) : .custom(initialCwd)
        }
        if rememberedAgentDefault {
            return .agentDefault
        }
        if let rememberedCwd, !rememberedCwd.isEmpty {
            return recentCwds.contains(rememberedCwd) ? .recent(rememberedCwd) : .custom(rememberedCwd)
        }
        return .agentDefault
    }
}
