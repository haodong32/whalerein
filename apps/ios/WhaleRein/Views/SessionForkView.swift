// Fork and the scoped mutation receipt shown beside it.

import SwiftUI
import WhaleReinMobile

struct SessionForkView: View {
    @Environment(\.dismiss) private var dismiss

    let hostId: String
    let session: SessionSummary
    let bridge: AppStateBridge?
    var openConversation: (String, SessionSummary) -> Void = { _, _ in }
    var refresh: (() async -> Void)?

    @State private var started = false

    private var fork: ForkSessionView? {
        guard started else { return nil }
        return bridge?.sessionManagement?.fork
    }

    var body: some View {
        NavigationStack {
            List {
                Section {
                    LabeledContent(L10nKey.sessionsDetailsHost.key) {
                        Text(verbatim: hostId)
                    }
                    LabeledContent(L10nKey.sessionsTitle.key) {
                        Text(verbatim: session.sessionId)
                    }
                }

                content
            }
            .navigationTitle(L10nKey.sessionsForkTitle.string)
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10nKey.commonDone.key) { dismiss() }
                        .accessibilityIdentifier("fork.done")
                }
            }
            .task(id: "\(hostId)/\(session.sessionId)") {
                started = false
                await bridge?.forkSession(hostId: hostId, sessionId: session.sessionId)
                started = true
            }
        }
    }

    @ViewBuilder
    private var content: some View {
        switch fork?.status ?? .idle {
        case .idle, .submitting:
            Section {
                HStack(spacing: 8) {
                    ProgressView()
                    Text(L10nKey.commonLoading.key)
                }
                .accessibilityIdentifier("fork.progress")
            }
        case .failed:
            let code = fork?.error.map { AppStateBridge.appErrorCode($0.code) } ?? .internalError
            Section {
                Text(L10nKey.errorKey(for: code).key)
                    .foregroundStyle(.red)
                    .accessibilityIdentifier("fork.error")
                if fork?.retryable ?? true {
                    Button(L10nKey.commonRetry.key) {
                        Task {
                            await bridge?.forkSession(hostId: hostId, sessionId: session.sessionId)
                        }
                    }
                    .accessibilityIdentifier("fork.retry")
                }
            }
        case .confirmed, .uncertain:
            if let fork {
                Section {
                    MutationReceiptView(
                        status: fork.status,
                        reasonCode: fork.reasonCode,
                        warningCode: fork.warningCode,
                        phase: fork.phase,
                        operationId: fork.operationId
                    )
                    if let directory = fork.workingDirectory {
                        LabeledContent(L10nKey.sessionsForkSharedDirectory.key) {
                            Text(verbatim: directory)
                                .accessibilityIdentifier("fork.directory")
                        }
                    } else if fork.status == .confirmed {
                        Label(
                            L10nKey.sessionsForkDirectoryUnavailable.string,
                            systemImage: "exclamationmark.triangle"
                        )
                        .foregroundStyle(.orange)
                        .accessibilityIdentifier("fork.directoryUnavailable")
                    }
                    if let childId = fork.childSessionId {
                        LabeledContent(L10nKey.sessionsTitle.key) {
                            Text(verbatim: childId)
                                .accessibilityIdentifier("fork.childId")
                        }
                    }
                }

                Section {
                    if fork.status == .confirmed, let childId = fork.childSessionId {
                        Button(L10nKey.sessionsForkOpenChild.key) {
                            let nowMs = Int64(Date().timeIntervalSince1970 * 1000)
                            let child = fork.child
                            let summary = bridge?.sessionRows.first(where: { $0.sessionId == childId })
                                ?? SessionRow(
                                    hostId: child?.hostId ?? hostId,
                                    sessionId: child?.sessionId ?? childId,
                                    title: child.flatMap { $0.title.isEmpty ? nil : $0.title } ?? childId,
                                    cwd: child?.cwd ?? fork.workingDirectory ?? "",
                                    createdAtUnixMs: child?.createdAtUnixMs ?? nowMs,
                                    updatedAtUnixMs: child?.updatedAtUnixMs ?? nowMs,
                                    running: child?.running ?? false,
                                    agentAvailable: child?.agentAvailable ?? true,
                                    blank: child?.blank ?? false,
                                    archived: false,
                                    queuedPrompts: child?.queuedPrompts ?? 0,
                                    instanceId: child?.instanceId ?? session.instanceId,
                                    canFork: child?.canFork ?? false,
                                    status: .idle
                                )
                            openConversation(hostId, summary)
                            if let refresh { Task { await refresh() } }
                            dismiss()
                        }
                        .accessibilityIdentifier("fork.openChild")
                    } else if fork.status == .uncertain {
                        Text(verbatim: fork.reconcileKey ?? fork.operationId ?? "")
                            .font(.caption.monospaced())
                            .foregroundStyle(.secondary)
                            .accessibilityIdentifier("fork.reconcile")
                        Button(L10nKey.sessionsReceiptLookup.string) {
                            Task {
                                await refresh?()
                                dismiss()
                            }
                        }
                        .accessibilityIdentifier("fork.lookup")
                    }
                }
            }
        }
    }
}
