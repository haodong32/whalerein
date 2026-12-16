// Session details and its model section.

import SwiftUI
import WhaleReinMobile

struct SessionDetailsView: View {
    @Environment(\.dismiss) private var dismiss

    let hostId: String
    let session: SessionSummary
    let cached: Bool
    let bridge: AppStateBridge?
    var openConversation: (String, SessionSummary) -> Void = { _, _ in }
    var refresh: (() async -> Void)?

    @State private var hasLoaded = false

    private var management: SessionManagementSnapshot? {
        guard let snapshot = bridge?.sessionManagement,
              snapshot.session?.hostId == hostId,
              snapshot.session?.sessionId == session.sessionId
        else { return nil }
        return snapshot
    }

    var body: some View {
        NavigationStack {
            List {
                Section {
                    LabeledContent(L10nKey.sessionsDetailsHost.key) {
                        Text(verbatim: hostId)
                            .accessibilityIdentifier("details.host")
                    }
                    LabeledContent(L10nKey.sessionsTitle.key) {
                        Text(verbatim: session.sessionId)
                            .accessibilityIdentifier("details.session")
                    }
                    if cached {
                        Label(L10nKey.sessionsDetailsCached.key, systemImage: "internaldrive")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .accessibilityIdentifier("details.cached")
                    }
                }

                detailSection
                if let bridge {
                    SessionModelSection(
                        hostId: hostId,
                        sessionId: session.sessionId,
                        supported: management?.details?.capabilities?.modelSelection ?? true,
                        bridge: bridge
                    )
                }
            }
            .navigationTitle(L10nKey.sessionsDetailsTitle.string)
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10nKey.commonDone.key) { dismiss() }
                        .accessibilityIdentifier("details.done")
                }
            }
            .task(id: "\(hostId)/\(session.sessionId)") {
                hasLoaded = false
                await bridge?.loadSessionDetails(hostId: hostId, sessionId: session.sessionId)
                hasLoaded = true
            }
        }
    }

    @ViewBuilder
    private var detailSection: some View {
        let status = hasLoaded ? (management?.detailsStatus ?? .idle) : .loading
        switch status {
        case .idle, .loading:
            Section {
                HStack(spacing: 8) {
                    ProgressView()
                    Text(L10nKey.commonLoading.key)
                }
                .accessibilityIdentifier("details.loading")
            }
        case .failed:
            let code = management?.detailsError.map { AppStateBridge.appErrorCode($0.code) } ?? .unavailable
            Section {
                Text(L10nKey.sessionsDetailsUnavailable.string)
                    .font(.headline)
                    .accessibilityIdentifier("details.unavailable")
                Text(L10nKey.errorKey(for: code).key)
                    .foregroundStyle(.secondary)
                Text(verbatim: session.title)
                    .foregroundStyle(.secondary)
            }
        case .ready:
            if let detail = management?.details, detail.sessionId == session.sessionId {
                Section {
                    LabeledContent(L10nKey.sessionsTitle.key) {
                        Text(verbatim: detail.title)
                    }
                    if !detail.cwd.isEmpty {
                        LabeledContent(L10nKey.sessionsDetailsCwd.key) {
                            Text(verbatim: detail.cwd)
                                .accessibilityIdentifier("details.cwd")
                        }
                    }
                    LabeledContent(L10nKey.sessionsDetailsCreated.key) {
                        Text(detail.createdAt, format: .dateTime)
                    }
                    LabeledContent(L10nKey.sessionsDetailsUpdated.key) {
                        Text(detail.updatedAt, format: .dateTime)
                    }
                    LabeledContent(L10nKey.sessionsRunning.key) {
                        Text(detail.running ? L10nKey.sessionsRunning.string : L10nKey.sessionsStatusIdle.string)
                    }
                    if !detail.origin.isEmpty {
                        LabeledContent(L10nKey.sessionsDetailsOrigin.key) {
                            Text(verbatim: detail.origin)
                        }
                    }
                    if !detail.parentSessionId.isEmpty {
                        LabeledContent(L10nKey.sessionsDetailsParent.key) {
                            Text(verbatim: detail.parentSessionId)
                        }
                    }
                    if detail.queuedPrompts > 0 {
                        LabeledContent(L10nKey.sessionsDetailsQueue.key) {
                            Text(verbatim: String(detail.queuedPrompts))
                        }
                    }
                } header: {
                    Text(cached ? L10nKey.sessionsDetailsCached.key : L10nKey.sessionsDetailsLive.key)
                }
            }
        }
    }
}
