// Session-scoped management actions opened from the conversation title or list:
// details carry identifiers, and Fork is a direct flow into the forked child.

import SwiftUI
import WhaleReinMobile

extension RootView {
    var createTargetHostId: String? {
        app.conversation?.hostId ?? app.selectedHostId ?? app.bridge?.hosts.first?.hostId
    }

    @ToolbarContentBuilder
    var conversationToolbar: some ToolbarContent {
        if let hostId = createTargetHostId, app.bridge?.canCreateSession(hostId: hostId) == true {
            ToolbarItem(placement: .topBarTrailing) {
                Button {
                    app.presentation.createHostId = hostId
                    app.presentation.showsCreate = true
                } label: {
                    Image(systemName: "square.and.pencil")
                }
                .accessibilityLabel(Text(L10n.sessionsCreateTitle.key))
                .accessibilityIdentifier("conversation.create")
            }
        }
    }

    // MARK: - Fork

    /// Fork from the conversation title menu or a session list row. Core inserts
    /// the confirmed child into its inventory; the shell opens it by identity so
    /// switcher search, project or archive filters cannot block navigation.
    func startFork(hostId: String, sessionId: String) {
        guard app.presentation.forkingSessionId == nil else { return }
        app.presentation.forkingSessionId = "\(hostId)/\(sessionId)"
        Task { await runFork(hostId: hostId, sessionId: sessionId) }
    }

    func runFork(hostId: String, sessionId: String) async {
        let forkKey = "\(hostId)/\(sessionId)"
        guard let bridge = app.bridge else {
            if app.presentation.forkingSessionId == forkKey {
                app.presentation.forkingSessionId = nil
            }
            return
        }
        let generation = app.activationGeneration
        let lifecycle = app.lifecycleEpoch
        let retainedChildId = await bridge.forkSession(hostId: hostId, sessionId: sessionId)
        // A fork belongs to the identity and activation that started it. Drop a
        // late completion after revocation, reset, sign-out or replacement so
        // it cannot open a session, present a notice, or show a stale failure.
        guard app.activationGeneration == generation,
              app.lifecycleEpoch == lifecycle,
              app.isPaired,
              !app.isAccessBlocked
        else {
            if app.presentation.forkingSessionId == forkKey {
                app.presentation.forkingSessionId = nil
            }
            return
        }
        bridge.refresh(.sessionManagement)
        bridge.refresh(.sessionList)
        if app.presentation.forkingSessionId == forkKey {
            app.presentation.forkingSessionId = nil
        }

        let fork = forkReceipt(bridge: bridge, sessionId: sessionId)
        // A scope change can clear the scoped fork receipt while Core retains
        // the confirmed child for this Host. Surface it as a one-time notice
        // instead of reporting a failure; the scoped path keeps its direct
        // navigation below.
        if fork?.status != .confirmed,
           let retained = bridge.retainedMutation,
           retained.kind == "fork",
           retained.hostId == hostId,
           !retained.sessionId.isEmpty,
           retainedChildId == retained.sessionId {
            let childTitle = childRow(
                bridge: bridge,
                hostId: hostId,
                sessionId: retained.sessionId
            )?.title ?? ""
            guard app.isPaired, !app.isAccessBlocked else { return }
            app.presentNotice(
                .sessionCreated(
                    hostId: hostId,
                    sessionId: retained.sessionId,
                    title: childTitle
                )
            )
            return
        }
        switch fork?.status {
        case .confirmed:
            guard let childId = fork?.childSessionId, !childId.isEmpty else {
                app.presentation.forkFailure = ForkFailure(
                    hostId: hostId,
                    sessionId: sessionId,
                    message: L10nKey.sessionsReceiptLookup.string
                )
                return
            }
            let childTitle = fork?.child?.title
                ?? childRow(bridge: bridge, hostId: hostId, sessionId: childId)?.title
                ?? ""
            app.openConversation(hostId: hostId, sessionId: childId, title: childTitle)
        case .uncertain:
            app.presentation.forkFailure = ForkFailure(
                hostId: hostId,
                sessionId: sessionId,
                message: L10nKey.sessionsReceiptUncertain.string
            )
        case .failed:
            let message = fork?.error.map {
                L10nKey.errorKey(for: AppStateBridge.appErrorCode($0.code)).string
            } ?? L10nKey.errorInternal.string
            app.presentation.forkFailure = ForkFailure(
                hostId: hostId,
                sessionId: sessionId,
                message: message
            )
        case .idle, .submitting, .none:
            let message = bridge.lastErrorCode.map {
                L10nKey.errorKey(for: AppStateBridge.appErrorCode($0)).string
            } ?? L10nKey.errorInternal.string
            app.presentation.forkFailure = ForkFailure(
                hostId: hostId,
                sessionId: sessionId,
                message: message
            )
        }
    }

    private func forkReceipt(
        bridge: AppStateBridge,
        sessionId: String
    ) -> ForkSessionView? {
        guard let management = bridge.sessionManagement else { return nil }
        if let parent = management.fork.parentSessionId, parent != sessionId {
            return nil
        }
        return management.fork
    }

    private func childRow(
        bridge: AppStateBridge,
        hostId: String,
        sessionId: String
    ) -> SessionRow? {
        bridge.sessionRows.first { $0.hostId == hostId && $0.sessionId == sessionId }
    }
}

enum ConversationManagement: Identifiable {
    case details(hostId: String, sessionId: String)

    var id: String {
        switch self {
        case .details(let hostId, let sessionId): "details/\(hostId)/\(sessionId)"
        }
    }
}

/// One failed or uncertain fork awaiting Retry / Refresh.
struct ForkFailure: Identifiable {
    let id = UUID()
    let hostId: String
    let sessionId: String
    let message: String
}

// MARK: - Root chrome helpers

extension RootView {
    var runtimeContextMarker: RuntimeContextMarker {
        RuntimeContextMarker(
            environment: app.activeInstance?.environment,
            isFixture: runtime.environment.usesFixtures,
            hidesDeveloperStatus: developerStatusHidden
        )
    }

    var serviceSelection: ServiceSelectionContext {
        runtime.serviceSelectionContext
    }

    func sheet(_ route: AppRoute) -> Binding<Bool> {
        Binding(
            get: { canPresentRootSheet(route) },
            set: { updateRootSheet(route, presented: $0) }
        )
    }

    var currentScopedId: String? {
        guard let active = app.conversation else { return nil }
        return "\(active.hostId)/\(active.sessionId)"
    }

    var developerStatusHidden: Bool {
        #if ENABLE_DEV_TOOLS
        runtime.hidesDeveloperStatus
        #else
        false
        #endif
    }

    /// Label for the developer environment watermark. `nil` in product builds
    /// and whenever the developer-tools toggle hides developer status.
    var environmentWatermarkText: String? {
        #if ENABLE_DEV_TOOLS
        guard !developerStatusHidden else { return nil }
        return EnvironmentWatermark.label(for: app.activeInstance?.environment)
        #else
        return nil
        #endif
    }

    var forkProgressBanner: some View {
        HStack(spacing: 8) {
            ProgressView()
                .controlSize(.small)
            Text(L10nKey.conversationForkInProgress.key)
                .font(.footnote.weight(.medium))
                .foregroundStyle(.primary)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .background(.regularMaterial, in: Capsule())
        .overlay(
            Capsule().strokeBorder(Color(.separator).opacity(0.4), lineWidth: 0.5)
        )
        .padding(.top, 8)
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("conversation.fork.progress")
    }
}
