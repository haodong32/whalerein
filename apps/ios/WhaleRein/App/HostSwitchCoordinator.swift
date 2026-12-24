// Host switching, session-list refresh and conversation navigation for
// the paired root. It forwards user Host choices to Core through
// ``AppRuntime/applySelectedHost`` and re-projects the root placeholder
// after a switch loads the new Host.

import Foundation
import Network
import WhaleReinMobile

/// Owns one orchestration seam for ``AppRuntime``.
///
/// The coordinator is stateless: every field it reads or writes lives on
/// the runtime it receives, so replacing the activation stays a runtime
/// concern and the call graph keeps its activation-generation fences.
@MainActor
final class HostSwitchCoordinator {
    unowned let runtime: AppRuntime

    init(runtime: AppRuntime) {
        self.runtime = runtime
    }

    func openConversation(hostId: String, session: SessionSummary) {
        openConversation(hostId: hostId, sessionId: session.sessionId, title: session.title)
    }

    /// Open a conversation by identity. Core resolves the Host-scoped
    /// inventory row even when the visible session list filters hide it, so a
    /// confirmed create never depends on the row appearing in the filtered list.
    func openConversation(hostId: String, sessionId: String, title: String = "") {
        // A late create/fork/notice/retained completion must never navigate an
        // unpaired, signed-out, revoked or access-blocked runtime.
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
        runtime.conversation = next
        runtime.applySelectedHost(hostId)
        runtime.isOfflineCached = (runtime.bridge?.sessionList?.showingCached ?? false) && runtime.bridge?.sessionHostId == hostId
        runtime.dismissSheet()
        runtime.rootState = .ready
        // A runtime replaced while backgrounded performs launch restore, but
        // the watch must stay stopped until the ordered foreground resume; the
        // resume opens the selected conversation by identity.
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
    }

    func closeConversation() {
        runtime.conversation = nil
        runtime.deferredForegroundOpen = nil
        runtime.bridge?.closeConversation()
    }

    /// The cached marker belongs to the active conversation, never to another
    /// session whose details happen to be inspected at the same time.
    func isCachedConversation(hostId: String, sessionId: String) -> Bool {
        runtime.isOfflineCached
            && runtime.conversation?.hostId == hostId
            && runtime.conversation?.sessionId == sessionId
    }

    func refreshSwitcher() async {
        guard !runtime.isRevoked else { return }
        let generation = runtime.activationGeneration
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
        // Ownership: bootstrap owns the first Host and session load for an
        // activation. The list can refresh the Host list here, but it must not
        // start a competing session load while bootstrap is still running.
        guard !runtime.isBootstrapInFlight else { return }
        runtime.resolvePendingDeepLink()
        let hosts = bridge.hosts
        let selected = runtime.selectedHostId.flatMap { id in
            hosts.contains(where: { $0.hostId == id }) ? id : nil
        }
        let defaultHost = bridge.shell?.defaultHost.flatMap { id in
            hosts.contains(where: { $0.hostId == id }) ? id : nil
        }
        let hostId = bridge.shell?.landing.pairedActiveHostId
            .flatMap { id in hosts.contains(where: { $0.hostId == id }) ? id : nil }
            ?? selected
            ?? defaultHost
            ?? hosts.first(where: \.online)?.hostId
            ?? hosts.first?.hostId
        runtime.applySelectedHost(hostId)
        if let active = runtime.conversation,
           !hosts.contains(where: { $0.hostId == active.hostId }) {
            runtime.closeConversation()
            runtime.rootState = hosts.isEmpty ? .empty(.noHosts) : .ready
        }
        guard let hostId else {
            runtime.rootState = .empty(.noHosts)
            return
        }
        await runtime.shellLaunch.loadSessionsForRuntime(hostId: hostId)
        guard generation == runtime.activationGeneration else { return }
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
            hostHasSessions: !bridge.sessionRows.isEmpty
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
        await runtime.shellLaunch.loadSessionsForRuntime(hostId: hostId)
        guard generation == runtime.activationGeneration, let bridge = runtime.bridge else { return }
        if let access = bridge.shell?.access {
            runtime.applyCoreAccess(access)
        }
        runtime.rootState = AppRuntime.rootStateAfterHostSwitch(
            current: runtime.rootState,
            conversationOpen: runtime.conversation != nil,
            hostsEmpty: bridge.hosts.isEmpty,
            hostHasSessions: !bridge.sessionRows.isEmpty
        )
    }
}

@MainActor
extension AppRuntime {
    func openConversation(hostId: String, session: SessionSummary) {
        openConversation(hostId: hostId, sessionId: session.sessionId, title: session.title)
    }

    func openConversation(hostId: String, sessionId: String, title: String = "") {
        hostSwitch.openConversation(hostId: hostId, sessionId: sessionId, title: title)
    }

    func closeConversation() {
        hostSwitch.closeConversation()
    }

    func isCachedConversation(hostId: String, sessionId: String) -> Bool {
        return hostSwitch.isCachedConversation(hostId: hostId, sessionId: sessionId)
    }

    func refreshSwitcher() async {
        await hostSwitch.refreshSwitcher()
    }

    func selectHostInSwitcher(_ hostId: String) async {
        await hostSwitch.selectHostInSwitcher(hostId)
    }
}
