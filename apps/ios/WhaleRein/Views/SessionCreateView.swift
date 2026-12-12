// Half-sheet new-conversation flow: Agent, working directory, advanced options.

import SwiftUI
import WhaleReinMobile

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
                agentSection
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
            .navigationTitle(L10n.sessionsCreateTitle.key)
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(L10n.commonCancel.key) { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10n.sessionsCreateAction.key) {
                        Task { await submit() }
                    }
                    .disabled(!canSubmit)
                    .accessibilityIdentifier("create.submit")
                }
            }
            .task {
                await bridge?.loadCreateSupport(hostId: hostId)
                if agentId == nil { agentId = effectiveAgentId }
                if folderPath.isEmpty {
                    folderPath = initialCwd ?? recentFolders.compactMap(\.path).first ?? ""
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
            } else if agents.count == 1, let agent = agents.first {
                LabeledContent {
                    Text(verbatim: agent.name)
                } label: {
                    Label(L10n.sessionsCreateAgent.key, systemImage: "cpu")
                }
            } else {
                Picker(L10n.sessionsCreateAgent.key, selection: $agentId) {
                    Text(L10n.sessionsCreateAgent.key).tag(Optional<String>.none)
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
            ForEach(recentFolders) { folder in
                if let path = folder.path {
                    directoryRow(
                        selected: directoryMode == .folder && folderPath == path,
                        title: folder.name,
                        subtitle: path
                    ) {
                        folderPath = path
                        directoryMode = .folder
                    }
                }
            }
            if recentFolders.isEmpty {
                Text(L10n.sessionsCreateNoFolders.key)
                    .foregroundStyle(.secondary)
            }
            directoryRow(
                selected: directoryMode == .agentDefault,
                title: L10n.sessionsCreateUseDefaults.string,
                subtitle: nil
            ) {
                directoryMode = .agentDefault
            }

            directoryRow(
                selected: directoryMode == .custom,
                title: L10n.sessionsCreateCustomPath.string,
                subtitle: directoryMode == .custom ? nil : L10n.sessionsCreateCustomHint.string
            ) {
                directoryMode = .custom
            }
            if directoryMode == .custom {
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

    private func directoryRow(
        selected: Bool,
        title: String,
        subtitle: String?,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            HStack(spacing: 10) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: title).foregroundStyle(.primary)
                    if let subtitle, !subtitle.isEmpty {
                        Text(verbatim: subtitle)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                }
                Spacer(minLength: 8)
                if selected {
                    Image(systemName: "checkmark")
                        .fontWeight(.semibold)
                        .foregroundStyle(.tint)
                }
            }
            .contentShape(Rectangle())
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
        let now = Int64(Date().timeIntervalSince1970 * 1000)
        let row = SessionRow(
            hostId: hostId,
            sessionId: sessionId,
            title: sessionId,
            cwd: cwd ?? "",
            createdAtUnixMs: now,
            updatedAtUnixMs: now,
            running: false,
            agentAvailable: true,
            blank: true,
            archived: false,
            queuedPrompts: 0,
            instanceId: agentId,
            canFork: false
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
        let paths = recentFolders.compactMap(\.path)
        guard let first = paths.first else { return "/" }
        var components = URL(fileURLWithPath: first).pathComponents
        for path in paths.dropFirst() {
            let other = URL(fileURLWithPath: path).pathComponents
            var length = 0
            while length < components.count, length < other.count, components[length] == other[length] {
                length += 1
            }
            components = Array(components.prefix(length))
        }
        if components.count > 1 { components.removeLast() }
        let base = NSString.path(withComponents: components)
        return base.hasSuffix("/") ? base : base + "/"
    }
}