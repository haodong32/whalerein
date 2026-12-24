// Cold-start entry, launch restore and the paired-root bootstrap on
// behalf of ``AppRuntime``. The coordinator owns the activation's first
// Host/session load ordering and the deep-link/retry recovery seams; all
// observable state stays on the runtime it is given.

import Foundation
import Network
import WhaleReinMobile

/// Owns one orchestration seam for ``AppRuntime``.
///
/// The coordinator is stateless: every field it reads or writes lives on
/// the runtime it receives, so replacing the activation stays a runtime
/// concern and the call graph keeps its activation-generation fences.
@MainActor
final class ShellLaunchCoordinator {
    unowned let runtime: AppRuntime

    init(runtime: AppRuntime) {
        self.runtime = runtime
    }

    func start() async {
        let generation = runtime.activationGeneration
        await runtime.launchRestore()
        guard generation == runtime.activationGeneration else { return }
        applyScenarioEntry()
        if let launchInterval = runtime.launchInterval {
            AppSignposts.endLaunch(launchInterval)
            self.runtime.launchInterval = nil
        }
        runtime.appLog.log(.info, .runtime, "app.launched")
    }

    private func applyScenarioEntry() {
        switch runtime.environment.scenario.entry {
        case .settings: runtime.router.present(.settings)
        case .diagnostics: runtime.router.present(.diagnostics)
        case .sessionSwitcher, .conversation, .standalonePairing, .cloudSignIn, .serviceSelection:
            break
        }
    }

    func launchRestore() async {
        guard !runtime.didFinishLaunchRestore else { return }
        let generation = runtime.activationGeneration
        if let task = runtime.launchRestoreTask {
            if runtime.launchRestoreGeneration == generation {
                await task.value
                return
            }
            task.cancel()
        }
        // Retain the runtime for the duration of the restore: the original
        // `[weak self]` + `guard let self` capture kept the runtime alive, and
        // the coordinator's `unowned` link must not outlive it.
        let task = Task { [runtime] in
            await runtime.shellLaunch.performLaunchRestore(generation: generation)
        }
        runtime.launchRestoreTask = task
        runtime.launchRestoreGeneration = generation
        await task.value
        if runtime.launchRestoreGeneration == generation {
            runtime.launchRestoreTask = nil
            runtime.launchRestoreGeneration = nil
        }
    }

    /// One cold-start entry point.
    ///
    /// Core's `Bootstrap` publishes the local cache projection (Hosts, auth and
    /// the last/default Host's cached sessions) before the dispatch returns, then
    /// refreshes the authoritative shell, the Cloud directory and the Host's
    /// sessions on fenced background branches. The shell therefore leaves the
    /// blocking `.restoring` state as soon as that first projection is available
    /// and keeps it only when there is no local projection at all; the remaining
    /// reconciliation arrives through the pushed snapshots.
    func performLaunchRestore(generation: UInt64) async {
        guard generation == runtime.activationGeneration else { return }
        defer {
            if generation == runtime.activationGeneration {
                runtime.didFinishLaunchRestore = true
            }
        }
        #if DEBUG
        if let probe = runtime.launchRestoreProbe {
            await probe(generation)
            guard generation == runtime.activationGeneration else { return }
        }
        #endif
        guard let bridge = runtime.bridge else { return }
        let shellRevision = bridge.shell?.revision ?? 0
        let sessionRevision = bridge.sessionList?.revision ?? 0

        // One entry point owns the cold start: the shell issues no separate
        // shell refresh, Host load or session load alongside it.
        do {
            try await bridge.dispatch(.bootstrap)
        } catch {
            guard generation == runtime.activationGeneration else { return }
            if let access = bridge.shell?.access { runtime.applyCoreAccess(access) }
            if !runtime.isAccessBlocked {
                runtime.rootState = .failed(error.coreErrorCode)
            }
            return
        }
        guard generation == runtime.activationGeneration else { return }

        // Fixtures need the deterministic cache/authoritative publish before the
        // root is routed. A live launch never waits here: the cache-first
        // projection is already published when `Bootstrap` returns, and the
        // background branches reconcile through the pushed snapshots.
        if runtime.environment.usesFixtures {
            _ = await bridge.waitForProjectionSettlement(
                shellRevision: shellRevision,
                sessionRevision: sessionRevision
            )
            guard generation == runtime.activationGeneration else { return }
        }

        if let access = bridge.shell?.access {
            runtime.applyCoreAccess(access)
        }
        switch bridge.shell?.access {
        case .revoked?, .upgradeRequired?:
            return
        case .none?, nil:
            break
        }
        // A successful authoritative projection that reports no retained access
        // block confirms the Host is usable again. Clear a blocking root left by
        // an earlier pairing or launch attempt so the unpaired path can fall
        // through to the welcome/invitation root.
        switch runtime.rootState {
        case .failed, .upgradeRequired:
            runtime.rootState = .restoring
        default:
            break
        }
        guard !runtime.isRevoked, !runtime.isAccessBlocked else { return }
        runtime.refreshPairedState()
        runtime.activation.clearUnownedIdentityFilesIfNeeded()

        if bridge.hasLocalShellProjection {
            runtime.applySelectedHost(
                bridge.shell?.landing.pairedActiveHostId
                    ?? bridge.shell?.lastSession?.hostId
                    ?? bridge.shell?.defaultHost
            )
            // The cache-first publish already carries the retained Cloud account;
            // seeding it here keeps Settings and the switcher correct without a
            // second Cloud/account read.
            await seedCloudFromShell(bridge)
            guard generation == runtime.activationGeneration else { return }
            await settlePairedRootFromProjection(generation: generation)
            return
        }

        // No local projection (first launch or a signed-out Cloud install): keep
        // the full-screen restoring state until the authoritative account read
        // lands.
        if let cloud = runtime.cloudSignIn {
            await cloud.restore()
            // The Cloud restore's auto-opened Host is the shell's routing hint
            // until Core's landing projection reports the active Host.
            if let autoOpenedHostId = cloud.autoOpenedHostId {
                runtime.applySelectedHost(autoOpenedHostId)
            }
            guard generation == runtime.activationGeneration else { return }
            if let access = bridge.shell?.access { runtime.applyCoreAccess(access) }
            switch bridge.shell?.access {
            case .revoked?, .upgradeRequired?:
                return
            case .none?, nil:
                break
            }
        }
        if runtime.isAccessBlocked { return }
        runtime.refreshPairedState()
        runtime.activation.clearUnownedIdentityFilesIfNeeded()
        runtime.applySelectedHost(
            bridge.shell?.landing.pairedActiveHostId
                ?? runtime.selectedHostId
                ?? bridge.shell?.lastSession?.hostId
                ?? bridge.shell?.defaultHost
        )
        guard runtime.isPaired else { return }
        // The cache-less branch has no cached session page, so it loads the
        // selected Host's first page once before routing.
        if let hostId = runtime.selectedHostId {
            await runtime.shellLaunch.loadSessionsForRuntime(hostId: hostId)
            guard generation == runtime.activationGeneration else { return }
            if let access = bridge.shell?.access { runtime.applyCoreAccess(access) }
            guard !runtime.isAccessBlocked else { return }
        }
        await settlePairedRootFromProjection(generation: generation)
    }

    /// Seed the Cloud presentation from Core's cache-first projection. The
    /// account and directory come from the publish Bootstrap already made, so
    /// this performs no network read.
    private func seedCloudFromShell(_ bridge: AppStateBridge) async {
        guard let cloud = runtime.cloudSignIn, cloud.phase == .signedOut else {
            runtime.cloudSignIn?.applyShellDirectory()
            return
        }
        guard bridge.shellCloudAccount != nil else { return }
        await cloud.applyShellRestore(allowAutoRoute: false)
    }

    /// Route the paired root from the projection that is already published,
    /// without issuing any network read. The cache-first page and the ordered
    /// bootstrap branches keep this projection current afterwards.
    private func settlePairedRootFromProjection(generation: UInt64) async {
        guard generation == runtime.activationGeneration, let bridge = runtime.bridge else { return }
        guard !runtime.isRevoked, !runtime.isAccessBlocked, runtime.isPaired else { return }
        if let access = bridge.shell?.access {
            runtime.applyCoreAccess(access)
        }
        guard !runtime.isAccessBlocked else { return }
        let hosts = bridge.hosts
        guard !hosts.isEmpty else {
            runtime.rootState = .empty(.noHosts)
            return
        }
        if let code = bridge.hostsLoadError, bridge.hostsLoadStatus == .failed {
            runtime.rootState = .failed(code)
            return
        }
        if let error = bridge.sessionList?.error,
           bridge.sessionList?.displayState == .failed {
            runtime.rootState = .failed(error.code)
            return
        }
        // A session inherited from Core's projection can be hidden from the
        // visible list; one details read detects a revoked hidden session at
        // cold start without a blocking shell-level session load.
        await bridge.refreshHiddenOpenSessionDetails()
        if let access = bridge.shell?.access {
            runtime.applyCoreAccess(access)
        }
        guard !runtime.isAccessBlocked else { return }
        // A conversation opened while the projection was settling (a deep link
        // or a user selection) owns the root.
        if runtime.conversation != nil {
            runtime.didBootstrap = true
            return
        }
        runtime.resolvePendingDeepLink()
        if runtime.conversation != nil {
            runtime.didBootstrap = true
            return
        }
        let host: HostRow
        if case let .openSession(targetHostId, _, _) = runtime.pendingDeepLink,
           let matched = hosts.first(where: { $0.hostId == targetHostId }) {
            host = matched
        } else if let activeHostId = bridge.shell?.landing.pairedActiveHostId,
                  let matched = hosts.first(where: { $0.hostId == activeHostId }) {
            // Core's landing is the single answer for the Host to show.
            host = matched
        } else {
            host = hosts.first(where: { $0.hostId == runtime.selectedHostId })
                ?? hosts.first(where: { $0.hostId == bridge.shell?.defaultHost })
                ?? hosts.first(where: \.online)
                ?? hosts[0]
        }
        runtime.applySelectedHost(host.hostId)
        // Policy A is Core's landing decision: a running or confirming last
        // session on the active Host opens directly. Fixture scenarios keep
        // their deterministic open behavior below.
        if !runtime.environment.usesFixtures,
           let landed = AppRuntime.landingConversation(
               landing: bridge.shell?.landing,
               hostId: host.hostId,
               lastSession: bridge.shell?.lastSession
           ) {
            runtime.openConversation(
                hostId: host.hostId,
                sessionId: landed.sessionId,
                title: landed.title
            )
            return
        }
        let sessions = bridge.sessionRows
        guard !sessions.isEmpty else {
            runtime.pendingDeepLink = nil
            runtime.rootState = .empty(.noSessions)
            return
        }
        runtime.didBootstrap = true
        if runtime.environment.scenario.entry == .sessionSwitcher {
            runtime.rootState = .ready
            return
        }
        if runtime.environment.usesFixtures {
            let restored = bridge.shell?.lastSession
            let session = sessions.first(where: {
                restored?.hostId == host.hostId && $0.sessionId == restored?.sessionId
            }) ?? sessions[0]
            runtime.openConversation(hostId: host.hostId, session: session)
            return
        }
        runtime.rootState = .ready
    }

    func loadSessionsForRuntime(hostId: String) async {
        guard let bridge = runtime.bridge else { return }
        #if DEBUG
        if let probe = runtime.sessionLoadProbe {
            await probe(hostId)
        }
        #endif
        await bridge.loadSessions(hostId: hostId)
    }

    func bootstrapConversation() async {
        let generation = runtime.activationGeneration
        let epoch = runtime.bootstrapEpoch
        let linkSequenceAtStart = runtime.deepLinkSequence
        let hadPendingLink = runtime.pendingDeepLink != nil
        guard runtime.isPaired, runtime.conversation == nil, !runtime.didBootstrap,
              runtime.bootstrappingGeneration != generation || runtime.bootstrappingEpoch != epoch
        else { return }
        runtime.bootstrappingGeneration = generation
        runtime.bootstrappingEpoch = epoch
        runtime.rootState = .restoring
        defer {
            if runtime.bootstrappingGeneration == generation, runtime.bootstrappingEpoch == epoch {
                runtime.bootstrappingGeneration = nil
                runtime.bootstrappingEpoch = nil
            }
        }

        await runtime.bridge?.loadHosts()
        if let access = runtime.bridge?.shell?.access {
            runtime.applyCoreAccess(access)
        }
        guard generation == runtime.activationGeneration,
              epoch == runtime.bootstrapEpoch,
              runtime.isPaired,
              !runtime.isAccessBlocked
        else { return }

        if let code = runtime.bridge?.hostsLoadError {
            if runtime.bridge?.hostsLoadStatus == .failed {
                runtime.rootState = .failed(code)
                return
            }
        }

        if let error = runtime.bridge?.sessionList?.error {
            let code = error.code
            if runtime.bridge?.sessionList?.displayState == .failed {
                runtime.rootState = .failed(code)
                return
            }
        }

        let hosts = runtime.bridge?.hosts ?? []
        guard !hosts.isEmpty else {
            runtime.rootState = .empty(.noHosts)
            return
        }
        if case let .openSession(targetHostId, _, _) = runtime.pendingDeepLink,
           !hosts.contains(where: { $0.hostId == targetHostId }) {
            runtime.pendingDeepLink = nil
        }

        // A runtime replaced while backgrounded must not start its Host probe
        // either; the ordered foreground resume restarts it.
        if !runtime.scene.defersObservationStart {
            runtime.bridge?.startHostMonitor(hostIds: hosts.map(\.hostId))
        }
        let host: HostRow
        if case let .openSession(targetHostId, _, _) = runtime.pendingDeepLink,
           let matched = hosts.first(where: { $0.hostId == targetHostId }) {
            host = matched
        } else if let activeHostId = runtime.bridge?.shell?.landing.pairedActiveHostId,
                  let matched = hosts.first(where: { $0.hostId == activeHostId }) {
            host = matched
        } else {
            host = hosts.first(where: { $0.hostId == runtime.selectedHostId })
                ?? hosts.first(where: { $0.hostId == runtime.bridge?.shell?.defaultHost })
                ?? hosts.first(where: { $0.online })
                ?? hosts[0]
        }
        runtime.applySelectedHost(host.hostId)

        await runtime.shellLaunch.loadSessionsForRuntime(hostId: host.hostId)
        if let access = runtime.bridge?.shell?.access {
            runtime.applyCoreAccess(access)
        }
        guard generation == runtime.activationGeneration,
              epoch == runtime.bootstrapEpoch,
              runtime.isPaired,
              !runtime.isAccessBlocked
        else { return }
        if let error = runtime.bridge?.sessionList?.error {
            let code = error.code
            if runtime.bridge?.sessionList?.displayState == .failed {
                runtime.rootState = .failed(code)
                return
            }
        }

        // A conversation opened while bootstrap was awaiting (a deep link or a
        // user selection) owns the root. Resolve a link that arrived during the
        // load, then skip the default restore if a link was requested or
        // consumed during this pass; otherwise an unrelated last session would
        // replace the target.
        if runtime.conversation != nil {
            runtime.didBootstrap = true
            return
        }
        let linkActivity = hadPendingLink || runtime.deepLinkSequence != linkSequenceAtStart
        if runtime.pendingDeepLink != nil || linkActivity {
            runtime.resolvePendingDeepLink()
            if runtime.conversation != nil {
                runtime.didBootstrap = true
                return
            }
            if runtime.pendingDeepLink != nil {
                runtime.didBootstrap = true
                return
            }
            if linkActivity {
                runtime.pendingDeepLink = nil
                runtime.didBootstrap = true
                runtime.rootState = .ready
                return
            }
        }

        let sessions = runtime.bridge?.sessionRows ?? []
        // Policy A is Core's landing decision: a running or confirming last
        // session on the active Host opens directly. Fixture scenarios keep
        // their deterministic open behavior below.
        if !runtime.environment.usesFixtures,
           let landed = AppRuntime.landingConversation(
               landing: runtime.bridge?.shell?.landing,
               hostId: host.hostId,
               lastSession: runtime.bridge?.shell?.lastSession
           ) {
            runtime.openConversation(
                hostId: host.hostId,
                sessionId: landed.sessionId,
                title: landed.title
            )
            return
        }
        guard !sessions.isEmpty else {
            runtime.pendingDeepLink = nil
            runtime.rootState = .empty(.noSessions)
            return
        }
        runtime.didBootstrap = true
        if runtime.environment.scenario.entry == .sessionSwitcher {
            runtime.rootState = .ready
            return
        }
        if runtime.environment.usesFixtures {
            let restored = runtime.bridge?.shell?.lastSession
            let session = sessions.first(where: {
                restored?.hostId == host.hostId && $0.sessionId == restored?.sessionId
            }) ?? sessions[0]
            runtime.openConversation(hostId: host.hostId, session: session)
            return
        }
        runtime.rootState = .ready
    }

    /// Deep-link / push-notification entry point. Routes directly to the target
    /// host and session, overriding the default cold-start landing.
    func handleDeepLink(_ target: AppRuntime.DeepLinkTarget) {
        guard !runtime.isRevoked else { return }
        runtime.deepLinkSequence &+= 1
        runtime.pendingDeepLink = target
        guard runtime.isPaired else { return }
        runtime.resolvePendingDeepLink()
    }

    /// Consume the single pending deep-link target once the Host list is
    /// authoritative for the current activation. A target missing from an
    /// in-flight list stays pending so the completing load can resolve it.
    func resolvePendingDeepLink() {
        guard !runtime.isRevoked, runtime.isPaired, let target = runtime.pendingDeepLink,
              case let .openSession(hostId, sessionId, _) = target,
              let bridge = runtime.bridge
        else { return }
        guard bridge.hostsLoadStatus != .loading else { return }
        guard bridge.hosts.contains(where: { $0.hostId == hostId }) else {
            // The published Host projection is the evidence that the target is
            // absent: a cache-first or authoritative list that has arrived and
            // does not contain the Host discards the link. An explicit load that
            // failed with no rows also settles it.
            if !bridge.hosts.isEmpty || bridge.hostsLoadStatus == .failed {
                runtime.pendingDeepLink = nil
            }
            return
        }
        let title = bridge.sessionRows.first(where: {
            $0.hostId == hostId && $0.sessionId == sessionId
        })?.title ?? ""
        runtime.pendingDeepLink = nil
        runtime.openConversation(hostId: hostId, sessionId: sessionId, title: title)
    }

    func retryLaunch() async {
        // A blocked root (failed / upgrade required) can own an open
        // conversation from before the failure. Bootstrap only restores when
        // none is open, so a retry that keeps the stale conversation would be
        // a no-op; drop it before re-attempting the authoritative load.
        if runtime.conversation != nil {
            runtime.bridge?.closeConversation()
            runtime.conversation = nil
        }
        runtime.didBootstrap = false
        // A pairing-time incompatibility leaves the runtime unpaired, where
        // `bootstrapConversation` cannot run. A fresh launch restore re-reads
        // the authoritative access/shell state instead: it re-enters the
        // welcome/pairing root when the Host is compatible again, and only
        // re-presents the upgrade surface when it is not.
        if !runtime.isPaired {
            runtime.didFinishLaunchRestore = false
            await runtime.launchRestore()
            return
        }
        await runtime.bootstrapConversation()
    }

    /// Single recovery entry for a root blocked on launch (failed / upgrade
    /// required). `RootChromeViews` routes the upgrade placeholder here instead
    /// of calling the launch internals inline, so the wire from the button to
    /// the recovery path is one named seam.
    func retryBlockedRoot() async {
        await runtime.retryLaunch()
    }

    @discardableResult
    func retryConfiguration() async -> Bool {
        guard !runtime.environment.usesFixtures, !runtime.isSwitchingInstance else {
            return runtime.environment.configuration != nil
        }
        runtime.isSwitchingInstance = true
        defer { runtime.isSwitchingInstance = false }
        runtime.discardStandalonePairingSession()
        let rootDir = runtime.environment.dataDirectory
        let config: AppConfigurationStore
        do {
            config = try AppComposition.makeConfigurationStore(dataDirectory: rootDir)
        } catch {
            runtime.appLog.log(
                .error,
                .runtime,
                "app.configuration.failed",
                fields: ["stage": "retry", "code": ((error as? BootstrapError) ?? .configuration).logToken]
            )
            return false
        }
        let active = config.activeInstance
        var newBridge: AppStateBridge?
        var nextBootstrapError: BootstrapError?
        do {
            newBridge = try await runtime.environment.makeBridge(for: active)
        } catch {
            nextBootstrapError = (error as? BootstrapError) ?? .bridgeUnavailable(.internal)
            runtime.appLog.log(
                .error,
                .runtime,
                "app.bridge.failed",
                fields: ["stage": "retry", "code": ((error as? BootstrapError) ?? .configuration).logToken]
            )
        }
        let options = self.runtime.options
        let diagnosticSink = CoreDiagnosticBridge(log: runtime.appLog)
        runtime.environment = AppEnvironment(
            appVersion: runtime.environment.appVersion,
            dataDirectory: rootDir,
            scenario: runtime.environment.scenario,
            clock: runtime.environment.clock,
            uuid: runtime.environment.uuid,
            configuration: config,
            activeInstance: active,
            usesFixtures: false,
            bridgeFactory: { instance in
                try await AppComposition.makeLiveBridge(
                    for: instance,
                    options: options,
                    diagnosticSink: diagnosticSink
                )
            },
            backgroundExecution: runtime.environment.backgroundExecution
        )
        runtime.bridge?.closeConversation()
        runtime.bridge?.stopHostMonitor()
        runtime.activationGeneration &+= 1
        runtime.lifecycleEpoch &+= 1
        let generation = runtime.activationGeneration
        runtime.activation.clearActivationScopedPresentation()
        runtime.bridge = newBridge
        runtime.bootstrapError = nextBootstrapError
        runtime.activeInstance = active
        runtime.dataDirectory = rootDir
        runtime.didFinishLaunchRestore = false
        runtime.rootState = .restoring
        runtime.reasoningVisible = config.reasoningVisible
        runtime.defaultRunningDelivery = config.defaultRunningDelivery
        runtime.conversation = nil
        runtime.didBootstrap = false
        runtime.refreshPairedState()
        runtime.revokedOverride = nil
        runtime.prefersInvitationAfterDeviceReset = false
        runtime.applySelectedHost(
            newBridge?.shell?.landing.pairedActiveHostId
                ?? newBridge?.shell?.lastSession?.hostId
                ?? newBridge?.shell?.defaultHost
        )
        runtime.forwardDefaultRunningDelivery()
        runtime.activation.rebuildActivationModels(for: active, bridge: newBridge)
        await runtime.launchRestore()
        runtime.sceneLifecycle.reconcileSceneAfterRuntimeReplacement(generation: generation)
        return true
    }
}

@MainActor
extension AppRuntime {
    func start() async {
        await shellLaunch.start()
    }

    func launchRestore() async {
        await shellLaunch.launchRestore()
    }

    func bootstrapConversation() async {
        await shellLaunch.bootstrapConversation()
    }

    func handleDeepLink(_ target: AppRuntime.DeepLinkTarget) {
        shellLaunch.handleDeepLink(target)
    }

    func resolvePendingDeepLink() {
        shellLaunch.resolvePendingDeepLink()
    }

    func retryLaunch() async {
        await shellLaunch.retryLaunch()
    }

    func retryBlockedRoot() async {
        await shellLaunch.retryBlockedRoot()
    }

    @discardableResult
    func retryConfiguration() async -> Bool {
        return await shellLaunch.retryConfiguration()
    }
}
