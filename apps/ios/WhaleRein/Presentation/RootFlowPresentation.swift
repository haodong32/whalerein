// Root-level shell sequencing kept out of `RootView.swift`: the create-sheet
// Host capture, session-list navigation, Host switching, retained-result
// notices and the fork flow. Core owns every business decision; this owner only
// orders the shell's navigation and presentation around Core's projections, so
// the root views stay pure renderers.

import Foundation
import WhaleReinMobile

@MainActor
struct RootFlowPresentation {
    let app: AppRuntime

    // MARK: - Create sheet

    /// Host a create sheet targets: the open conversation, then the transient
    /// switcher selection, then Core's first Host.
    var createTargetHostId: String? {
        app.conversation?.hostId ?? app.selectedHostId ?? app.bridge?.hosts.first?.hostId
    }

    /// Activation/lifecycle snapshot for a create sheet opened from this root.
    var currentCreateLifecycle: SessionCreateLifecycle {
        SessionCreateLifecycle(
            activationGeneration: app.activationGeneration,
            lifecycleEpoch: app.lifecycleEpoch
        )
    }

    /// A create completion may navigate or surface a notice only while the
    /// activation is unchanged and the shell is still paired and unblocked.
    func createLifecycleIsCurrent(_ lifecycle: SessionCreateLifecycle) -> Bool {
        app.activationGeneration == lifecycle.activationGeneration
            && app.lifecycleEpoch == lifecycle.lifecycleEpoch
            && app.isPaired
            && !app.isAccessBlocked
            && !app.isRevoked
    }

    func presentCreateSheet(hostId: String) {
        app.presentation.invalidateForkPresentation()
        app.presentation.createHostId = hostId
        app.presentation.showsCreate = true
    }

    func dismissCreateSheet() {
        app.presentation.createHostId = nil
    }

    // MARK: - Session list and Host switching

    /// Standalone-only invitation entry; `nil` in Cloud mode, where a computer
    /// joins by signing in with the same account on the desktop Hub.
    var standaloneAddHostAction: (() -> Void)? {
        app.activeInstance?.isStandalone == true ? { app.openManualPairing() } : nil
    }

    func refreshSwitcher() async {
        await app.refreshSwitcher()
    }

    func selectHost(_ hostId: String) async {
        await app.selectHostInSwitcher(hostId)
    }

    func open(_ row: SessionRow) {
        app.openConversation(hostId: row.hostId, session: row)
    }

    /// Open a confirmed session by identity; Core resolves its inventory row
    /// even when the visible list filters would hide it.
    func openSession(hostId: String, sessionId: String) {
        guard app.isPaired, !app.isAccessBlocked else { return }
        app.openConversation(hostId: hostId, sessionId: sessionId)
    }

    func showDetails(hostId: String, sessionId: String) {
        app.presentation.invalidateForkPresentation()
        app.presentation.management = .details(hostId: hostId, sessionId: sessionId)
    }

    // MARK: - Next review

    /// Jump to the other session Core projects as waiting on the user, then ask
    /// the conversation's pending-input slot to open its first actionable
    /// approval or question. Both facts come from the same conversation
    /// snapshot; the shell only routes.
    func openAttentionSession(_ target: AttentionSessionTarget) {
        guard app.isPaired, !app.isAccessBlocked else { return }
        app.openConversation(
            hostId: target.session.hostId,
            sessionId: target.session.sessionId,
            title: target.title
        )
        app.bridge?.setPendingSessionFocus(
            hostId: target.session.hostId,
            sessionId: target.session.sessionId,
            target: .anyPending
        )
    }

    func openSettings() {
        app.presentation.invalidateForkPresentation()
        app.router.present(.settings)
    }

    func reportRetainedCreate(hostId: String, sessionId: String) {
        guard app.isPaired, !app.isAccessBlocked else { return }
        app.presentNotice(
            .sessionCreated(hostId: hostId, sessionId: sessionId, title: "")
        )
    }

    // MARK: - Fork

    /// Fork from the conversation title menu or a session list row. Core inserts
    /// the confirmed child into its inventory; the shell opens it by identity so
    /// switcher search, project or archive filters cannot block navigation.
    func startFork(hostId: String, sessionId: String) {
        guard app.presentation.forkingSessionId == nil else { return }
        app.presentation.forkPresentationToken &+= 1
        let token = app.presentation.forkPresentationToken
        app.presentation.forkingSessionId = "\(hostId)/\(sessionId)"
        Task {
            await runFork(hostId: hostId, sessionId: sessionId, presentationToken: token)
        }
    }

    func runFork(
        hostId: String,
        sessionId: String,
        presentationToken: UInt64? = nil
    ) async {
        let forkKey = "\(hostId)/\(sessionId)"
        let token = presentationToken ?? app.presentation.forkPresentationToken
        guard let bridge = app.bridge else {
            clearForkProgress(forkKey, token: token)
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
            clearForkProgress(forkKey, token: token)
            return
        }
        let presentationCurrent = app.presentation.forkPresentationToken == token
        clearForkProgress(forkKey, token: token)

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
        // The fork surface was dismissed or superseded while the request was in
        // flight (navigation, another fork, new-conversation sheet). A confirmed
        // child may still be reported as a retained one-time notice; it must
        // never force navigation or overwrite the newer surface with a failure.
        guard presentationCurrent else {
            let confirmedChild = (fork?.status == .confirmed ? fork?.childSessionId : nil)
                ?? retainedChildId
            if let childId = confirmedChild, !childId.isEmpty {
                let childTitle = fork?.child?.title
                    ?? childRow(bridge: bridge, hostId: hostId, sessionId: childId)?.title
                    ?? ""
                app.presentNotice(
                    .sessionCreated(
                        hostId: hostId,
                        sessionId: childId,
                        title: childTitle
                    )
                )
            }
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
                L10nKey.errorKey(for: $0.code).string
            } ?? L10nKey.errorInternal.string
            app.presentation.forkFailure = ForkFailure(
                hostId: hostId,
                sessionId: sessionId,
                message: message
            )
        case .idle, .submitting, .none:
            let message = bridge.lastErrorCode.map {
                L10nKey.errorKey(for: $0).string
            } ?? L10nKey.errorInternal.string
            app.presentation.forkFailure = ForkFailure(
                hostId: hostId,
                sessionId: sessionId,
                message: message
            )
        }
    }

    private func clearForkProgress(_ forkKey: String, token: UInt64) {
        guard app.presentation.forkPresentationToken == token else { return }
        if app.presentation.forkingSessionId == forkKey {
            app.presentation.forkingSessionId = nil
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
