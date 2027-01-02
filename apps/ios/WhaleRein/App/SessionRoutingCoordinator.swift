// Host switching, conversation navigation, notices, preferences, sheet
// dismissal and incoming URL routing for ``AppRuntime``.

import Foundation
import WhaleReinMobile

@MainActor
final class SessionRoutingCoordinator {
    unowned let runtime: AppRuntime

    init(runtime: AppRuntime) {
        self.runtime = runtime
    }

    // MARK: - Conversation & switcher navigation

    func openConversation(hostId: String, session: SessionSummary) {
        openConversation(hostId: hostId, sessionId: session.sessionId, title: session.title)
    }

    func openConversation(
        hostId: String,
        sessionId: String,
        title: String = "",
        focus: AppRuntime.SessionFocus? = nil
    ) {
        guard !runtime.isRevoked, runtime.isPaired, !runtime.isAccessBlocked else { return }
        runtime.bridge?.shellInstanceDirectory = AppStorageLocations.shellInstanceDirectory(
            for: runtime.activeInstance,
            rootDirectory: runtime.environment.dataDirectory,
            fileManager: runtime.fileManager
        )
        let next = AppRuntime.ActiveConversation(
            hostId: hostId,
            sessionId: sessionId,
            title: title
        )
        let alreadyOpen = runtime.conversation?.hostId == hostId
            && runtime.conversation?.sessionId == sessionId
            && runtime.bridge?.openHostId == hostId
            && runtime.bridge?.openSessionId == sessionId
            && runtime.bridge?.conversation?.status != .failed
        let previousHostId = runtime.selectedHostId
        runtime.conversation = next
        runtime.applySelectedHost(hostId)
        if !runtime.scene.defersObservationStart,
           previousHostId != nil,
           previousHostId != hostId {
            runtime.bridge?.startHostMonitor(hostIds: [hostId])
        }
        runtime.isOfflineCached = (runtime.bridge?.sessionList?.showingCached ?? false)
            && runtime.bridge?.sessionHostId == hostId
        runtime.dismissOwnedSheets()
        runtime.dismissSheet()
        runtime.rootState = .ready
        runtime.bridge?.setPendingSessionFocus(hostId: hostId, sessionId: sessionId, focus: focus)
        if !alreadyOpen {
            if runtime.scene.defersObservationStart {
                runtime.deferredForegroundOpen = next
            } else {
                runtime.bridge?.startOpeningConversation(
                    hostId: hostId,
                    sessionId: sessionId,
                    title: title
                )
            }
        }
        runtime.noteConversationOpened(hostId: hostId, sessionId: sessionId)
    }

    func closeConversation() {
        runtime.conversation = nil
        runtime.deferredForegroundOpen = nil
        runtime.noteConversationClosed()
        runtime.bridge?.closeConversation()
    }

    func isCachedConversation(hostId: String, sessionId: String) -> Bool {
        runtime.isOfflineCached
            && runtime.conversation?.hostId == hostId
            && runtime.conversation?.sessionId == sessionId
    }

    func refreshSwitcher() async {
        guard !runtime.isRevoked else { return }
        let generation = runtime.activationGeneration
        // Fast path: the switch surface already knows an authorized Host, so a
        // pull-to-refresh spends its measured round trip on the data plane (one
        // WebSocket page read) instead of waiting for the shell/directory
        // control plane first. The control-plane refresh still runs, but in the
        // background: on a high-latency Access route the serial order was the
        // multi-second part of the spinner, not the page read itself.
        if !runtime.isBootstrapInFlight, runtime.isPaired, !runtime.isAccessBlocked,
           currentSwitcherHostId() != nil {
            refreshShellInBackground(generation: generation)
            runtime.resolvePendingDeepLink()
            guard generation == runtime.activationGeneration else { return }
            if let hostId = currentSwitcherHostId() {
                runtime.applySelectedHost(hostId)
                closeConversationIfHostRemoved()
                await runtime.shellLaunch.loadSessionsForRuntime(hostId: hostId)
            }
            await finishSwitcherRefresh(generation: generation)
            return
        }
        await runtime.bridge?.loadHosts()
        guard generation == runtime.activationGeneration, let bridge = runtime.bridge else { return }
        if let access = bridge.shell?.access {
            runtime.applyCoreAccess(access)
        }
        guard !runtime.isAccessBlocked else { return }
        runtime.refreshPairedState()
        if !runtime.isPaired {
            runtime.closeConversation()
            if runtime.router.presented == .settings {
                runtime.router.dismiss()
            }
            return
        }
        guard !runtime.isBootstrapInFlight else { return }
        runtime.resolvePendingDeepLink()
        let hostId = currentSwitcherHostId()
        runtime.applySelectedHost(hostId)
        closeConversationIfHostRemoved()
        guard let hostId else {
            runtime.rootState = .empty(.noHosts)
            return
        }
        await runtime.shellLaunch.loadSessionsForRuntime(hostId: hostId)
        await finishSwitcherRefresh(generation: generation)
    }

    /// The Host the switcher should target under the current published shell
    /// projection. The shell's explicit selection wins: both opening a
    /// conversation and picking a Host in the switcher write it synchronously
    /// through `applySelectedHost`, while Core's landing/active Host can still
    /// name the previous Host while `SetActiveHost` is in flight. An explicit
    /// Host pick must outrank an already-open conversation, otherwise a refresh
    /// snaps the switcher back to the conversation's Host. The open
    /// conversation is the next authority for paths that have not published a
    /// selection yet, followed by Core's landing override, default Host, first
    /// online Host, first Host. `nil` means the projection does not authorize
    /// any Host yet, so the caller must refresh it before choosing one.
    private func currentSwitcherHostId() -> String? {
        guard let bridge = runtime.bridge else { return nil }
        let hosts = bridge.hosts
        // An open conversation was explicitly opened on its Host (deep link,
        // notification or session row), which also records that Host as the
        // explicit selection. It outranks Core's possibly stale landing Host
        // when no selection is published yet.
        let conversationHostId: String? = runtime.conversation?.hostId
        let conversationHost = conversationHostId.flatMap { id -> String? in
            hosts.contains(where: { $0.hostId == id }) ? id : nil
        }
        let selected = runtime.selectedHostId.flatMap { id -> String? in
            hosts.contains(where: { $0.hostId == id }) ? id : nil
        }
        let defaultHost = bridge.shell?.defaultHost.flatMap { id -> String? in
            hosts.contains(where: { $0.hostId == id }) ? id : nil
        }
        let landingHost = bridge.shell?.landing.pairedActiveHostId.flatMap { id -> String? in
            hosts.contains(where: { $0.hostId == id }) ? id : nil
        }
        return selected
            ?? conversationHost
            ?? landingHost
            ?? defaultHost
            ?? hosts.first(where: \.online)?.hostId
            ?? hosts.first?.hostId
    }

    /// Refresh the shell/directory control plane off the pull-to-refresh path.
    ///
    /// The refresh still publishes through Core exactly like the awaited path;
    /// it only stops holding the user's spinner. The activation generation fences
    /// every projection so a load started before an instance switch or a device
    /// reset cannot publish into the next activation.
    private func refreshShellInBackground(generation: UInt64) {
        guard let bridge = runtime.bridge else { return }
        Task { [weak self, runtime] in
            await bridge.loadHosts()
            guard let self, generation == runtime.activationGeneration else { return }
            if let access = bridge.shell?.access {
                runtime.applyCoreAccess(access)
            }
            guard !runtime.isAccessBlocked else { return }
            runtime.refreshPairedState()
            if !runtime.isPaired {
                runtime.closeConversation()
                if runtime.router.presented == .settings {
                    runtime.router.dismiss()
                }
                return
            }
            closeConversationIfHostRemoved()
        }
    }

    /// Close the open conversation when the authoritative Host projection no
    /// longer contains its Host, and land on the correct empty root.
    private func closeConversationIfHostRemoved() {
        guard let bridge = runtime.bridge else { return }
        guard let active = runtime.conversation,
              !bridge.hosts.contains(where: { $0.hostId == active.hostId })
        else { return }
        runtime.closeConversation()
        runtime.rootState = bridge.hosts.isEmpty ? .empty(.noHosts) : .ready
    }

    /// Publish the post-refresh projections once the switcher's data load has
    /// settled: Core's access/Paired state, the root state, and the cached-list
    /// flag. Every mutation is fenced by the activation generation.
    private func finishSwitcherRefresh(generation: UInt64) async {
        guard generation == runtime.activationGeneration, let bridge = runtime.bridge else { return }
        if let access = bridge.shell?.access {
            runtime.applyCoreAccess(access)
        }
        guard !runtime.isAccessBlocked else { return }
        runtime.refreshPairedState()
        if !runtime.isPaired {
            runtime.closeConversation()
            if runtime.router.presented == .settings {
                runtime.router.dismiss()
            }
            return
        }
        runtime.rootState = AppRuntime.rootStateAfterHostSwitch(
            current: runtime.rootState,
            conversationOpen: runtime.conversation != nil,
            hostsEmpty: bridge.hosts.isEmpty,
            hostHasSessions: !bridge.sessionRows.isEmpty,
            isSessionListLoading: AppStateBridge.sessionListDisplayState(
                bridge.sessionList,
                forHostId: runtime.selectedHostId ?? bridge.sessionList?.hostId
            ) == .loading
        )
        runtime.isOfflineCached = (bridge.sessionList?.showingCached ?? false)
            && bridge.sessionHostId == runtime.conversation?.hostId
    }

    func selectHostInSwitcher(_ hostId: String) async {
        let generation = runtime.activationGeneration
        guard runtime.isPaired, !runtime.isBootstrapInFlight,
              (runtime.bridge?.hosts ?? []).contains(where: { $0.hostId == hostId })
        else { return }
        runtime.applySelectedHost(hostId)
        // Bootstrap and Resume monitor only the active Host; switching Hosts
        // must move the monitor to the newly selected Host so its live presence
        // and auto-reconcile work immediately.
        if !runtime.scene.defersObservationStart {
            runtime.bridge?.startHostMonitor(hostIds: [hostId])
        }
        await runtime.shellLaunch.loadSessionsForRuntime(hostId: hostId)
        guard generation == runtime.activationGeneration, let bridge = runtime.bridge else { return }
        if let access = bridge.shell?.access {
            runtime.applyCoreAccess(access)
        }
        runtime.rootState = AppRuntime.rootStateAfterHostSwitch(
            current: runtime.rootState,
            conversationOpen: runtime.conversation != nil,
            hostsEmpty: bridge.hosts.isEmpty,
            hostHasSessions: !bridge.sessionRows.isEmpty,
            isSessionListLoading: AppStateBridge.sessionListDisplayState(
                bridge.sessionList,
                forHostId: hostId
            ) == .loading
        )
    }

    // MARK: - Notices, preferences, sheets & URLs

    func presentNotice(_ notice: AppNotice) {
        runtime.notice = notice
    }

    func dismissNotice() {
        runtime.notice = nil
    }

    func openNoticeSession() {
        guard case let .sessionCreated(hostId, sessionId, title) = runtime.notice else { return }
        runtime.notice = nil
        guard runtime.isPaired, !runtime.isAccessBlocked else { return }
        runtime.openConversation(hostId: hostId, sessionId: sessionId, title: title ?? "")
    }

    @discardableResult
    func setReasoningVisible(_ visible: Bool) -> BootstrapError? {
        let previous = runtime.reasoningVisible
        runtime.reasoningVisible = visible
        if let config = runtime.environment.configuration {
            do {
                _ = try config.setReasoningVisible(visible)
            } catch {
                runtime.reasoningVisible = previous
                return (error as? BootstrapError) ?? .configuration
            }
        }
        return nil
    }

    @discardableResult
    func setDefaultRunningDelivery(_ delivery: AppDeliveryChoice) -> BootstrapError? {
        let previous = runtime.defaultRunningDelivery
        runtime.defaultRunningDelivery = delivery
        if let config = runtime.environment.configuration {
            do {
                _ = try config.setDefaultRunningDelivery(delivery)
            } catch {
                runtime.defaultRunningDelivery = previous
                return (error as? BootstrapError) ?? .configuration
            }
        }
        forwardDefaultRunningDelivery()
        return nil
    }

    func forwardDefaultRunningDelivery() {
        guard let bridge = runtime.bridge else { return }
        let delivery = runtime.defaultRunningDelivery
        Task { await bridge.setDefaultRunningDelivery(delivery) }
    }

    func openManualPairing() {
        guard !runtime.isRevoked, runtime.activeInstance?.isStandalone == true else {
            runtime.appLog.log(.notice, .pairing, "pairing.manualPairingIgnored")
            return
        }
        if !runtime.isPaired {
            Task { [runtime] in await runtime.openStandalonePairingRoot() }
            return
        }
        runtime.openStandalonePairingFlow()
    }

    func dismissSheet() {
        runtime.router.dismiss()
    }

    func dismissOwnedSheets() {
        runtime.presentation.dismissOwnedSheets()
    }

    func handleOpenURL(_ url: URL) async {
        guard !runtime.isRevoked else { return }
        let generation = runtime.activationGeneration
        if CloudSignInModel.isCloudCallback(url) {
            guard generation == runtime.activationGeneration else { return }
            await runtime.cloudSignIn?.receiveCallback(url)
            return
        }
        // A session deep link (for example one tapped from a Live Activity)
        // maps onto the same `pendingDeepLink` path a notification tap uses.
        if let route = DeepLinkRoute(url: url) {
            guard generation == runtime.activationGeneration else { return }
            switch route.target {
            case let .session(hostId, sessionId, routeFocus):
                let focus: AppRuntime.SessionFocus? = switch routeFocus {
                case .approval:
                    .approval()
                case .question:
                    .question()
                case nil:
                    nil
                }
                runtime.handleDeepLink(
                    .openSession(hostId: hostId, sessionId: sessionId, focus: focus)
                )
            }
            return
        }
        guard InvitationParser.isPairingRoute(url) else {
            runtime.appLog.log(.notice, .pairing, "pairing.nonPairingLinkIgnored")
            return
        }
        guard generation == runtime.activationGeneration else { return }
        if let session = runtime.standaloneFlowSession {
            runtime.presentation.showsStandalonePairing = true
            await session.model.handleOpenURL(url)
            return
        }
        if runtime.activeInstance?.isStandalone == true, !runtime.isPaired {
            _ = await runtime.beginStandalonePairingFlow(initialURL: url, presentation: .root)
            return
        }
        _ = await runtime.beginStandalonePairingFlow(initialURL: url)
    }
}

@MainActor
extension AppRuntime {
    func openConversation(hostId: String, session: SessionSummary) {
        openConversation(hostId: hostId, sessionId: session.sessionId, title: session.title)
    }

    func openConversation(
        hostId: String,
        sessionId: String,
        title: String = "",
        focus: SessionFocus? = nil
    ) {
        sessionRouting.openConversation(
            hostId: hostId,
            sessionId: sessionId,
            title: title,
            focus: focus
        )
    }

    func closeConversation() {
        sessionRouting.closeConversation()
    }

    func isCachedConversation(hostId: String, sessionId: String) -> Bool {
        sessionRouting.isCachedConversation(hostId: hostId, sessionId: sessionId)
    }

    func refreshSwitcher() async {
        await sessionRouting.refreshSwitcher()
    }

    func selectHostInSwitcher(_ hostId: String) async {
        await sessionRouting.selectHostInSwitcher(hostId)
    }

    func presentNotice(_ notice: AppNotice) {
        sessionRouting.presentNotice(notice)
    }

    func dismissNotice() {
        sessionRouting.dismissNotice()
    }

    func openNoticeSession() {
        sessionRouting.openNoticeSession()
    }

    @discardableResult
    func setReasoningVisible(_ visible: Bool) -> BootstrapError? {
        sessionRouting.setReasoningVisible(visible)
    }

    @discardableResult
    func setDefaultRunningDelivery(_ delivery: AppDeliveryChoice) -> BootstrapError? {
        sessionRouting.setDefaultRunningDelivery(delivery)
    }

    func forwardDefaultRunningDelivery() {
        sessionRouting.forwardDefaultRunningDelivery()
    }

    func openManualPairing() {
        sessionRouting.openManualPairing()
    }

    func dismissSheet() {
        sessionRouting.dismissSheet()
    }

    func dismissOwnedSheets() {
        sessionRouting.dismissOwnedSheets()
    }

    func handleOpenURL(_ url: URL) async {
        await sessionRouting.handleOpenURL(url)
    }
}
