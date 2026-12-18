// Native new-conversation sheet: Agent picker (Multi-Agent only) and a vertical
// directory list. Cancel/Create live in the navigation bar; there is no sticky
// bottom bar, no Advanced section, and no duplicate quick-create path.
//
// Sections and submission live in `SessionCreateView+AgentSection.swift`,
// `+DirectorySection.swift`, and `+Submit.swift` to keep the file thin.

import SwiftUI
import WhaleReinMobile

struct SessionCreateView: View {
    @Environment(\.dismiss) var dismiss

    let hostId: String
    let bridge: AppStateBridge?
    /// Open the confirmed created session by identity; Core resolves its
    /// inventory row even when the visible list filters would hide it.
    let openConversation: (String, String) -> Void

    @State var agentId: String?
    @State var directory: DirectoryChoice
    @State var showsCustomPath = false
    @State var draftPath = ""
    @State var showsPathRequired = false
    @State var isSubmitting = false
    @State var errorKey: L10nKey?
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
        openConversation: @escaping (String, String) -> Void
    ) {
        self.hostId = hostId
        self.bridge = bridge
        self.openConversation = openConversation

        let onlineIds = Self.onlineAgentIds(bridge: bridge, hostId: hostId)
        let remembered = SessionCreateMemory.load(hostId: hostId)
        let resolved = Self.resolveAgentId(
            selected: bridge?.agentFilter,
            initial: initialAgentId ?? remembered?.agentId,
            onlineAgentIds: onlineIds
        )
        _agentId = State(initialValue: resolved)

        let recentCwds = bridge?.recentWorkspaces(prioritizing: resolved).map(\.cwd) ?? []
        let rememberedChoice = SessionCreateMemory.resolveDirectory(
            remembered: remembered,
            explicitCwd: initialCwd,
            recentCwds: recentCwds
        )
        switch rememberedChoice {
        case .folder(let cwd):
            _directory = State(initialValue: recentCwds.contains(cwd) ? .recent(cwd) : .custom(cwd))
        case .agentDefault:
            _directory = State(initialValue: .agentDefault)
        }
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
                    Button(L10nKey.commonCancel.key) { dismiss() }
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
            .sheet(isPresented: $showsCustomPath) {
                customPathSheet
            }
        }
    }
}
