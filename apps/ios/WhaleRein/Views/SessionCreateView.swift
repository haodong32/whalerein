// Create sheet for session management. Scoped to one Host; mutation results are
// read directly from Core's SessionManagementSnapshot.

import SwiftUI
import WhaleReinMobile

/// One management sheet. The scope is captured when the user opens the sheet so
/// a Host switch cannot retarget an in-flight request.
enum SessionManagementSheet: Identifiable {
    case create(hostId: String)
    case details(hostId: String, session: SessionSummary, cached: Bool)
    case fork(hostId: String, session: SessionSummary)

    var id: String {
        switch self {
        case .create(let hostId):
            return "create/\(hostId)"
        case .details(let hostId, let session, _):
            return "details/\(hostId)/\(session.sessionId)"
        case .fork(let hostId, let session):
            return "fork/\(hostId)/\(session.sessionId)"
        }
    }
}

struct SessionCreateView: View {
    @Environment(\.dismiss) private var dismiss

    let hostId: String
    let bridge: AppStateBridge?
    var openConversation: (String, SessionSummary) -> Void = { _, _ in }
    var refresh: (() async -> Void)?

    @State private var selectedAgentId: String?
    @State private var useDefaults = true
    @State private var workspaceId = ""
    @State private var cwd = ""
    @State private var agentPreset = ""
    @State private var preferredSessionId = ""

    private var createView: CreateSessionView? { bridge?.sessionManagement?.create }
    private var agents: [AppSessionAgent] { bridge?.agents(for: hostId) ?? [] }
    private var canCreate: Bool { bridge?.canCreateSession(hostId: hostId) ?? false }
    private var supportKnown: Bool { bridge?.createSupportKnown(hostId: hostId) ?? false }

    private var hasLocationConflict: Bool {
        !useDefaults
            && !workspaceId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !cwd.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private var effectiveAgentId: String? {
        if agents.count == 1 { return agents[0].agentId }
        return selectedAgentId
    }

    private var canSubmit: Bool {
        !hasLocationConflict
            && canCreate
            && (agents.isEmpty || effectiveAgentId != nil)
            && createView?.status != .submitting
    }

    var body: some View {
        NavigationStack {
            Form {
                if agents.count > 1 {
                    Picker(L10nKey.sessionsCreateAgent.key, selection: $selectedAgentId) {
                        Text(L10nKey.sessionsChooseAgent.key).tag(nil as String?)
                        ForEach(agents) { agent in
                            Text(verbatim: agent.name).tag(Optional(agent.agentId))
                        }
                    }
                    .accessibilityIdentifier("create.agent")
                } else if let agent = agents.first {
                    LabeledContent(L10nKey.sessionsCreateAgent.key) {
                        Text(verbatim: agent.name)
                    }
                }

                Section {
                    Toggle(L10nKey.sessionsCreateUseDefaults.key, isOn: $useDefaults)
                        .accessibilityIdentifier("create.useDefaults")
                }

                if !useDefaults {
                    Section {
                        TextField(L10nKey.sessionsCreateWorkspace.key, text: $workspaceId)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .accessibilityIdentifier("create.workspace")
                        TextField(L10nKey.sessionsCreateHostPath.key, text: $cwd)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .accessibilityIdentifier("create.cwd")
                        TextField(L10nKey.sessionsCreatePreset.key, text: $agentPreset)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .accessibilityIdentifier("create.preset")
                    } footer: {
                        Text(L10nKey.sessionsCreateLocationConflict.key)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }

                    Section {
                        TextField(L10nKey.sessionsCreatePreferredId.key, text: $preferredSessionId)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .accessibilityIdentifier("create.preferredId")
                    }
                }

                if hasLocationConflict {
                    Section {
                        Label(L10nKey.sessionsCreateLocationConflict.string, systemImage: "exclamationmark.triangle")
                            .foregroundStyle(.orange)
                            .accessibilityIdentifier("create.validation")
                    }
                }

                supportSection
                resultSection
            }
            .navigationTitle(L10nKey.sessionsCreateTitle.string)
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(L10nKey.commonCancel.key) { dismiss() }
                        .accessibilityIdentifier("create.cancel")
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10nKey.sessionsCreateAction.key) {
                        Task { await submit() }
                    }
                    .disabled(!canSubmit)
                    .accessibilityIdentifier("create.submit")
                }
            }
            .task {
                await bridge?.loadCreateSupport(hostId: hostId)
            }
        }
    }

    @ViewBuilder
    private var supportSection: some View {
        if !canCreate {
            Section {
                if supportKnown {
                    Text(L10nKey.sessionsCreateUnsupported.string)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("create.unsupported")
                } else {
                    HStack(spacing: 8) {
                        ProgressView()
                        Text(L10nKey.commonLoading.key)
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var resultSection: some View {
        if let create = createView {
            switch create.status {
            case .idle:
                EmptyView()
            case .submitting:
                Section {
                    HStack(spacing: 8) {
                        ProgressView()
                        Text(L10nKey.commonLoading.key)
                    }
                }
            case .failed:
                Section {
                    let code = create.error.map { AppStateBridge.appErrorCode($0.code) } ?? .internalError
                    Text(L10nKey.errorKey(for: code).key)
                        .foregroundStyle(.red)
                        .accessibilityIdentifier("create.error")
                    if create.retryable {
                        Button(L10nKey.commonRetry.key) {
                            Task { await submit() }
                        }
                        .accessibilityIdentifier("create.retry")
                    }
                }
            case .confirmed, .uncertain:
                Section {
                    MutationReceiptView(
                        status: create.status,
                        warningCode: create.warningCode,
                        phase: create.phase,
                        operationId: create.operationId
                    )
                    if let sessionId = create.sessionId {
                        LabeledContent(L10nKey.sessionsCreateReturnedId.key) {
                            Text(verbatim: sessionId)
                        }
                        .accessibilityIdentifier("create.returnedId")
                        if create.status == .confirmed {
                            Button(L10nKey.sessionsOpen.key) {
                                openSession(id: sessionId)
                            }
                            .accessibilityIdentifier("create.open")
                        }
                    }
                }
            }
        }
    }

    private func submit() async {
        guard let bridge else { return }
        let trimmedCwd = cwd.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedWorkspace = workspaceId.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedPreset = agentPreset.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedPreferred = preferredSessionId.trimmingCharacters(in: .whitespacesAndNewlines)
        let request = SessionCreateRequest(
            cwd: useDefaults || trimmedCwd.isEmpty ? nil : trimmedCwd,
            workspaceId: useDefaults || trimmedWorkspace.isEmpty ? nil : trimmedWorkspace,
            agentPreset: useDefaults || trimmedPreset.isEmpty ? nil : trimmedPreset,
            preferredSessionId: useDefaults || trimmedPreferred.isEmpty ? nil : trimmedPreferred,
            instanceId: effectiveAgentId
        )
        await bridge.createSession(hostId: hostId, request: request)
        if bridge.sessionManagement?.create.status == .confirmed,
           let sessionId = bridge.sessionManagement?.create.sessionId {
            openSession(id: sessionId)
        }
    }

    private func openSession(id: String) {
        let nowMs = Int64(Date().timeIntervalSince1970 * 1000)
        let summary = bridge?.sessionRows.first(where: { $0.sessionId == id })
            ?? SessionRow(
                hostId: hostId,
                sessionId: id,
                title: id,
                cwd: "",
                createdAtUnixMs: nowMs,
                updatedAtUnixMs: nowMs,
                running: false,
                agentAvailable: true,
                blank: false,
                archived: false,
                queuedPrompts: 0,
                instanceId: effectiveAgentId ?? "",
                canFork: false
            )
        openConversation(hostId, summary)
        dismiss()
    }
}
