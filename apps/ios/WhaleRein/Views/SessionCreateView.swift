// Half-sheet quick new-conversation flow: recent project chips, remembered
// Agent/folder per host, and optional custom path / advanced settings.

import SwiftUI
import WhaleReinMobile

/// Remembers the last Agent and working directory chosen per host so creating a
/// new task from mobile takes one tap. Cleared on sign-out / device reset.
enum SessionCreateMemory {
    struct Entry: Codable, Equatable {
        let agentId: String?
        let cwd: String?
    }

    private static let storageKey = "whalerein.sessionCreateMemory.v1"

    static func load(hostId: String) -> Entry? {
        guard let data = UserDefaults.standard.data(forKey: storageKey),
              let map = try? JSONDecoder().decode([String: Entry].self, from: data)
        else { return nil }
        return map[hostId]
    }

    static func save(hostId: String, agentId: String?, cwd: String?) {
        var map: [String: Entry] = [:]
        if let data = UserDefaults.standard.data(forKey: storageKey),
           let existing = try? JSONDecoder().decode([String: Entry].self, from: data) {
            map = existing
        }
        map[hostId] = Entry(agentId: agentId, cwd: cwd)
        if let encoded = try? JSONEncoder().encode(map) {
            UserDefaults.standard.set(encoded, forKey: storageKey)
        }
    }

    static func clearAll() {
        UserDefaults.standard.removeObject(forKey: storageKey)
    }
}

struct SessionCreateView: View {
    @Environment(\.dismiss) private var dismiss

    let hostId: String
    var initialAgentId: String?
    var initialCwd: String?
    let bridge: AppStateBridge?
    let openConversation: (SessionRow) -> Void

    @State private var agentId: String?
    @State private var directoryMode: DirectoryMode = .folder
    @State private var folderPath = ""
    @State private var customPath = ""
    @State private var advancedExpanded = false
    @State private var agentPreset = ""
    @State private var preferredSessionId = ""
    @State private var isSubmitting = false
    @State private var errorKey: L10nKey?

    private enum DirectoryMode: Hashable {
        case folder
        case agentDefault
        case custom
    }

    private var agents: [AppSessionAgent] {
        (bridge?.agents(for: hostId) ?? []).filter { $0.availability == "online" }
    }
    private var recentFolders: [SessionFolderGroup] {
        guard bridge?.sessionHostId == hostId else { return [] }
        return (bridge?.recentSessionFolders ?? []).filter { $0.path != nil }
    }
    static func resolveAgentId(
        selected: String?,
        initial: String?,
        onlineAgentIds: [String]
    ) -> String? {
        if let selected, onlineAgentIds.contains(selected) {
            return selected
        }
        if let initial, onlineAgentIds.contains(initial) {
            return initial
        }
        return onlineAgentIds.count == 1 ? onlineAgentIds[0] : nil
    }

    private var effectiveAgentId: String? {
        Self.resolveAgentId(
            selected: agentId,
            initial: initialAgentId,
            onlineAgentIds: agents.map(\.agentId)
        )
    }
    private var canSubmit: Bool {
        guard !isSubmitting, bridge?.canCreateSession(hostId: hostId) == true else { return false }
        guard effectiveAgentId != nil else { return false }
        if directoryMode == .custom {
            return !customPath.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        }
        if directoryMode == .folder {
            return !folderPath.isEmpty
        }
        return true
    }

    var body: some View {
        NavigationStack {
            Form {
                if agents.count != 1 {
                    agentSection
                }
                directorySection
                advancedSection
                if let errorKey {
                    Section {
                        Label(errorKey.key, systemImage: "exclamationmark.triangle")
                            .foregroundStyle(.red)
                            .accessibilityIdentifier("create.error")
                    }
                }
            }
            .safeAreaInset(edge: .bottom) {
                Button {
                    Task { await submit() }
                } label: {
                    HStack(spacing: 8) {
                        if isSubmitting {
                            ProgressView()
                                .controlSize(.small)
                                .tint(.white)
                        }
                        Text(L10n.sessionsCreateAction.key)
                            .fontWeight(.semibold)
                    }
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 4)
                }
                .glassButtonStyle(prominent: true, controlSize: .large)
                .disabled(!canSubmit)
                .accessibilityIdentifier("create.submit")
                .padding(.horizontal, 20)
                .padding(.vertical, 12)
                .background(.bar)
            }
            .navigationTitle(L10n.sessionsCreateTitle.key)
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(L10n.commonCancel.key) { dismiss() }
                }
            }
            .task {
                await bridge?.loadCreateSupport(hostId: hostId)
                let remembered = SessionCreateMemory.load(hostId: hostId)
                if agentId == nil {
                    agentId = Self.resolveAgentId(
                        selected: nil,
                        initial: initialAgentId ?? remembered?.agentId,
                        onlineAgentIds: agents.map(\.agentId)
                    ) ?? agents.first?.agentId
                }
                if folderPath.isEmpty {
                    folderPath = initialCwd
                        ?? remembered?.cwd
                        ?? recentFolders.compactMap(\.path).first
                        ?? ""
                }
                if folderPath.isEmpty && directoryMode == .folder {
                    directoryMode = .agentDefault
                }
                if customPath.isEmpty {
                    customPath = commonParent()
                }
            }
            .presentationDetents([.medium, .large])
            .presentationDragIndicator(.visible)
        }
    }

    private var agentSection: some View {
        Section(L10n.sessionsCreateAgent.key) {
            if agents.isEmpty {
                Text(L10n.sessionsAgentOffline.key).foregroundStyle(.secondary)
            } else {
                Picker(L10n.sessionsCreateAgent.key, selection: $agentId) {
                    ForEach(agents) { agent in
                        Text(verbatim: agent.name).tag(Optional(agent.agentId))
                    }
                }
                .accessibilityIdentifier("create.agent")
            }
        }
    }

    private var directorySection: some View {
        Section {
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 8) {
                    ForEach(recentFolders) { folder in
                        if let path = folder.path {
                            projectChip(
                                title: folder.name,
                                systemImage: "folder",
                                selected: directoryMode == .folder && folderPath == path
                            ) {
                                folderPath = path
                                directoryMode = .folder
                            }
                        }
                    }
                    projectChip(
                        title: L10n.sessionsCreateUseDefaults.string,
                        systemImage: "sparkles",
                        selected: directoryMode == .agentDefault
                    ) {
                        directoryMode = .agentDefault
                    }
                    projectChip(
                        title: L10n.sessionsCreateCustomPath.string,
                        systemImage: "plus",
                        selected: directoryMode == .custom
                    ) {
                        directoryMode = .custom
                    }
                }
                .padding(.vertical, 4)
            }
            .listRowInsets(EdgeInsets(top: 6, leading: 16, bottom: 6, trailing: 16))

            if directoryMode == .folder, !folderPath.isEmpty {
                Text(verbatim: folderPath)
                    .font(.caption.monospaced())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
            } else if directoryMode == .custom {
                TextField(L10n.sessionsCreateHostPath.key, text: $customPath)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .font(.callout.monospaced())
                    .accessibilityIdentifier("create.cwd")
            }
        } header: {
            Text(L10n.sessionsCreateWorkspace.key)
        } footer: {
            Text(L10n.sessionsCreateDirectoryNote.key)
        }
    }

    private func projectChip(
        title: String,
        systemImage: String,
        selected: Bool,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            Label(title, systemImage: systemImage)
                .font(.subheadline.weight(selected ? .semibold : .regular))
                .lineLimit(1)
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .foregroundStyle(selected ? Color.white : Color.primary)
                .background(
                    selected ? Color.accentColor : Color(.secondarySystemFill),
                    in: Capsule()
                )
        }
        .buttonStyle(.plain)
    }

    private var advancedSection: some View {
        DisclosureGroup(L10n.sessionsCreateAdvanced.string, isExpanded: $advancedExpanded) {
            TextField(L10n.sessionsCreatePreset.key, text: $agentPreset)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
            TextField(L10n.sessionsCreatePreferredId.key, text: $preferredSessionId)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
        }
    }

    private func submit() async {
        guard let bridge, let agentId = effectiveAgentId else { return }
        isSubmitting = true
        errorKey = nil
        defer { isSubmitting = false }
        let cwd: String?
        switch directoryMode {
        case .folder: cwd = folderPath.isEmpty ? nil : folderPath
        case .agentDefault: cwd = nil
        case .custom:
            cwd = customPath.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        let request = SessionCreateRequest(
            cwd: cwd,
            workspaceId: nil,
            agentPreset: trimmed(agentPreset),
            preferredSessionId: trimmed(preferredSessionId),
            instanceId: agentId
        )
        guard let sessionId = await bridge.createSession(hostId: hostId, request: request) else {
            errorKey = bridge.lastErrorCode.map { L10nKey.errorKey(for: AppStateBridge.appErrorCode($0)) } ?? .errorInternal
            return
        }
        SessionCreateMemory.save(hostId: hostId, agentId: agentId, cwd: cwd)
        let now = Int64(Date().timeIntervalSince1970 * 1000)
        let title: String = {
            if let cwd, !cwd.isEmpty {
                let last = URL(fileURLWithPath: cwd).lastPathComponent
                if !last.isEmpty && last != "/" { return last }
            }
            return L10n.sessionsCreateTitle.string
        }()
        let row = SessionRow(
            hostId: hostId,
            sessionId: sessionId,
            title: title,
            cwd: cwd ?? "",
            createdAtUnixMs: now,
            updatedAtUnixMs: now,
            running: false,
            agentAvailable: true,
            blank: true,
            archived: false,
            queuedPrompts: 0,
            instanceId: agentId,
            canFork: false,
            status: .idle
        )
        openConversation(row)
        Task { await bridge.loadSessions(hostId: hostId) }
        dismiss()
    }

    private func trimmed(_ value: String) -> String? {
        let value = value.trimmingCharacters(in: .whitespacesAndNewlines)
        return value.isEmpty ? nil : value
    }

    private func commonParent() -> String {
        guard bridge?.sessionHostId == hostId else { return "/" }
        return bridge?.suggestedCreateCwd ?? "/"
    }
}