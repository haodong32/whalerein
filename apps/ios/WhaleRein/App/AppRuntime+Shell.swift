// Shell lifecycle, navigation, switcher, pairing, and instance switching actions
// on AppRuntime.

import Foundation
import Network
import WhaleReinMobile

@MainActor
extension AppRuntime {
    func start() async {
        let generation = activationGeneration
        await launchRestore()
        guard generation == activationGeneration else { return }
        applyScenarioEntry()
        if let launchInterval {
            AppSignposts.endLaunch(launchInterval)
            self.launchInterval = nil
        }
        appLog.log(.info, .runtime, "app.launched")
    }

    private func applyScenarioEntry() {
        switch environment.scenario.entry {
        case .settings: router.present(.settings)
        case .diagnostics: router.present(.diagnostics)
        case .sessionSwitcher, .conversation, .standalonePairing, .cloudSignIn, .serviceSelection:
            break
        }
    }

    func launchRestore() async {
        guard !didFinishLaunchRestore else { return }
        let generation = activationGeneration
        if let task = launchRestoreTask {
            if launchRestoreGeneration == generation {
                await task.value
                return
            }
            task.cancel()
        }
        let task = Task { [weak self] in
            guard let self else { return }
            await self.performLaunchRestore(generation: generation)
        }
        launchRestoreTask = task
        launchRestoreGeneration = generation
        await task.value
        if launchRestoreGeneration == generation {
            launchRestoreTask = nil
            launchRestoreGeneration = nil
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
    private func performLaunchRestore(generation: UInt64) async {
        guard generation == activationGeneration else { return }
        defer {
            if generation == activationGeneration {
                didFinishLaunchRestore = true
            }
        }
        #if DEBUG
        if let probe = launchRestoreProbe {
            await probe(generation)
            guard generation == activationGeneration else { return }
        }
        #endif
        guard let bridge else { return }
        let shellRevision = bridge.shell?.revision ?? 0
        let sessionRevision = bridge.sessionList?.revision ?? 0

        // One entry point owns the cold start: the shell issues no separate
        // shell refresh, Host load or session load alongside it.
        do {
            try await bridge.dispatch(.bootstrap)
        } catch {
            guard generation == activationGeneration else { return }
            if let access = bridge.shell?.access { applyCoreAccess(access) }
            if !isAccessBlocked {
                rootState = .failed(error.appErrorCode)
            }
            return
        }
        guard generation == activationGeneration else { return }
        bridge.refresh(.shell)

        // Fixtures need the deterministic cache/authoritative publish before the
        // root is routed. A live launch never waits here: the cache-first
        // projection is already published when `Bootstrap` returns, and the
        // background branches reconcile through the pushed snapshots.
        if environment.usesFixtures {
            _ = await bridge.awaitProjectionSettlement(
                shellRevision: shellRevision,
                sessionRevision: sessionRevision
            )
            guard generation == activationGeneration else { return }
            bridge.refresh(.shell)
        }

        if let access = bridge.shell?.access {
            applyCoreAccess(access)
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
        switch rootState {
        case .failed, .upgradeRequired:
            rootState = .restoring
        default:
            break
        }
        guard !isRevoked, !isAccessBlocked else { return }
        refreshPairedState()
        clearUnownedIdentityFilesIfNeeded()

        if bridge.hasLocalShellProjection {
            applySelectedHost(
                bridge.shell?.landing.pairedActiveHostId
                    ?? bridge.shell?.lastSession?.hostId
                    ?? bridge.shell?.defaultHost
            )
            // The cache-first publish already carries the retained Cloud account;
            // seeding it here keeps Settings and the switcher correct without a
            // second Cloud/account read.
            await seedCloudFromShell(bridge)
            guard generation == activationGeneration else { return }
            await settlePairedRootFromProjection(generation: generation)
            return
        }

        // No local projection (first launch or a signed-out Cloud install): keep
        // the full-screen restoring state until the authoritative account read
        // lands.
        if let cloud = cloudSignIn {
            await cloud.restore()
            // The Cloud restore's auto-opened Host is the shell's routing hint
            // until Core's landing projection reports the active Host.
            if let autoOpenedHostId = cloud.autoOpenedHostId {
                applySelectedHost(autoOpenedHostId)
            }
            guard generation == activationGeneration else { return }
            bridge.refresh(.shell)
            if let access = bridge.shell?.access { applyCoreAccess(access) }
            switch bridge.shell?.access {
            case .revoked?, .upgradeRequired?:
                return
            case .none?, nil:
                break
            }
        }
        if isAccessBlocked { return }
        refreshPairedState()
        clearUnownedIdentityFilesIfNeeded()
        applySelectedHost(
            bridge.shell?.landing.pairedActiveHostId
                ?? selectedHostId
                ?? bridge.shell?.lastSession?.hostId
                ?? bridge.shell?.defaultHost
        )
        guard isPaired else { return }
        // The cache-less branch has no cached session page, so it loads the
        // selected Host's first page once before routing.
        if let hostId = selectedHostId {
            await loadSessionsForRuntime(hostId: hostId)
            guard generation == activationGeneration else { return }
            bridge.refresh(.shell)
            if let access = bridge.shell?.access { applyCoreAccess(access) }
            guard !isAccessBlocked else { return }
        }
        await settlePairedRootFromProjection(generation: generation)
    }

    /// Seed the Cloud presentation from Core's cache-first projection. The
    /// account and directory come from the publish Bootstrap already made, so
    /// this performs no network read.
    private func seedCloudFromShell(_ bridge: AppStateBridge) async {
        guard let cloud = cloudSignIn, cloud.phase == .signedOut else {
            cloudSignIn?.applyShellDirectory(bridge.shellCloudHosts)
            return
        }
        guard let account = bridge.shellCloudAccount else { return }
        await cloud.applyShellRestore(
            account: account,
            logoutPending: bridge.shell?.cloud.logoutPending ?? false,
            directory: bridge.shellCloudHosts,
            allowAutoRoute: false
        )
    }

    /// Route the paired root from the projection that is already published,
    /// without issuing any network read. The cache-first page and the ordered
    /// bootstrap branches keep this projection current afterwards.
    private func settlePairedRootFromProjection(generation: UInt64) async {
        guard generation == activationGeneration, let bridge else { return }
        guard !isRevoked, !isAccessBlocked, isPaired else { return }
        if let access = bridge.shell?.access {
            applyCoreAccess(access)
        }
        guard !isAccessBlocked else { return }
        let hosts = bridge.hosts
        guard !hosts.isEmpty else {
            rootState = .empty(.noHosts)
            return
        }
        if let code = bridge.hostsLoadError, bridge.hostsLoadStatus == .failed {
            rootState = .failed(code)
            return
        }
        if let error = bridge.sessionList?.error,
           bridge.sessionList?.displayState == .failed {
            rootState = .failed(AppStateBridge.appErrorCode(error.code))
            return
        }
        // A session inherited from Core's projection can be hidden from the
        // visible list; one details read detects a revoked hidden session at
        // cold start without a blocking shell-level session load.
        await bridge.refreshHiddenOpenSessionDetails()
        if let access = bridge.shell?.access {
            applyCoreAccess(access)
        }
        guard !isAccessBlocked else { return }
        // A conversation opened while the projection was settling (a deep link
        // or a user selection) owns the root.
        if conversation != nil {
            didBootstrap = true
            return
        }
        resolvePendingDeepLink()
        if conversation != nil {
            didBootstrap = true
            return
        }
        let host: HostRow
        if case let .openSession(targetHostId, _, _) = pendingDeepLink,
           let matched = hosts.first(where: { $0.hostId == targetHostId }) {
            host = matched
        } else if let activeHostId = bridge.shell?.landing.pairedActiveHostId,
                  let matched = hosts.first(where: { $0.hostId == activeHostId }) {
            // Core's landing is the single answer for the Host to show.
            host = matched
        } else {
            host = hosts.first(where: { $0.hostId == selectedHostId })
                ?? hosts.first(where: { $0.hostId == bridge.shell?.defaultHost })
                ?? hosts.first(where: \.online)
                ?? hosts[0]
        }
        applySelectedHost(host.hostId)
        // Policy A is Core's landing decision: a running or confirming last
        // session on the active Host opens directly. Fixture scenarios keep
        // their deterministic open behavior below.
        if !environment.usesFixtures,
           let landed = AppRuntime.landingConversation(
               landing: bridge.shell?.landing,
               hostId: host.hostId,
               lastSession: bridge.shell?.lastSession
           ) {
            openConversation(
                hostId: host.hostId,
                sessionId: landed.sessionId,
                title: landed.title
            )
            return
        }
        let sessions = bridge.sessionRows
        guard !sessions.isEmpty else {
            pendingDeepLink = nil
            rootState = .empty(.noSessions)
            return
        }
        didBootstrap = true
        if environment.scenario.entry == .sessionSwitcher {
            rootState = .ready
            return
        }
        if environment.usesFixtures {
            let restored = bridge.shell?.lastSession
            let session = sessions.first(where: {
                restored?.hostId == host.hostId && $0.sessionId == restored?.sessionId
            }) ?? sessions[0]
            openConversation(hostId: host.hostId, session: session)
            return
        }
        rootState = .ready
    }

    /// Bootstrap owns the activation's first Host and session load. The paired
    /// workbench appears before bootstrap finishes because `didFinishLaunchRestore`
    /// is set first, so the list's automatic refresh must not start a competing
    /// session load (which would supersede bootstrap's token and let bootstrap
    /// observe an empty in-flight page).
    private var isBootstrapInFlight: Bool {
        bootstrappingGeneration == activationGeneration
            && bootstrappingEpoch == bootstrapEpoch
    }

    private func loadSessionsForRuntime(hostId: String) async {
        guard let bridge else { return }
        #if DEBUG
        if let probe = sessionLoadProbe {
            await probe(hostId)
        }
        #endif
        await bridge.loadSessions(hostId: hostId)
    }

    func bootstrapConversation() async {
        let generation = activationGeneration
        let epoch = bootstrapEpoch
        let linkSequenceAtStart = deepLinkSequence
        let hadPendingLink = pendingDeepLink != nil
        guard isPaired, conversation == nil, !didBootstrap,
              bootstrappingGeneration != generation || bootstrappingEpoch != epoch
        else { return }
        bootstrappingGeneration = generation
        bootstrappingEpoch = epoch
        rootState = .restoring
        defer {
            if bootstrappingGeneration == generation, bootstrappingEpoch == epoch {
                bootstrappingGeneration = nil
                bootstrappingEpoch = nil
            }
        }

        await bridge?.loadHosts()
        if let access = bridge?.shell?.access {
            applyCoreAccess(access)
        }
        guard generation == activationGeneration,
              epoch == bootstrapEpoch,
              isPaired,
              !isAccessBlocked
        else { return }

        if let code = bridge?.hostsLoadError {
            if bridge?.hostsLoadStatus == .failed {
                rootState = .failed(code)
                return
            }
        }

        if let error = bridge?.sessionList?.error {
            let code = AppStateBridge.appErrorCode(error.code)
            if bridge?.sessionList?.displayState == .failed {
                rootState = .failed(code)
                return
            }
        }

        let hosts = bridge?.hosts ?? []
        guard !hosts.isEmpty else {
            rootState = .empty(.noHosts)
            return
        }
        if case let .openSession(targetHostId, _, _) = pendingDeepLink,
           !hosts.contains(where: { $0.hostId == targetHostId }) {
            pendingDeepLink = nil
        }

        // A runtime replaced while backgrounded must not start its Host probe
        // either; the ordered foreground resume restarts it.
        if !scene.defersObservationStart {
            bridge?.startHostMonitor(hostIds: hosts.map(\.hostId))
        }
        let host: HostRow
        if case let .openSession(targetHostId, _, _) = pendingDeepLink,
           let matched = hosts.first(where: { $0.hostId == targetHostId }) {
            host = matched
        } else if let activeHostId = bridge?.shell?.landing.pairedActiveHostId,
                  let matched = hosts.first(where: { $0.hostId == activeHostId }) {
            host = matched
        } else {
            host = hosts.first(where: { $0.hostId == selectedHostId })
                ?? hosts.first(where: { $0.hostId == bridge?.shell?.defaultHost })
                ?? hosts.first(where: { $0.online })
                ?? hosts[0]
        }
        applySelectedHost(host.hostId)

        await loadSessionsForRuntime(hostId: host.hostId)
        bridge?.refresh(.shell)
        if let access = bridge?.shell?.access {
            applyCoreAccess(access)
        }
        guard generation == activationGeneration,
              epoch == bootstrapEpoch,
              isPaired,
              !isAccessBlocked
        else { return }
        if let error = bridge?.sessionList?.error {
            let code = AppStateBridge.appErrorCode(error.code)
            if bridge?.sessionList?.displayState == .failed {
                rootState = .failed(code)
                return
            }
        }

        // A conversation opened while bootstrap was awaiting (a deep link or a
        // user selection) owns the root. Resolve a link that arrived during the
        // load, then skip the default restore if a link was requested or
        // consumed during this pass; otherwise an unrelated last session would
        // replace the target.
        if conversation != nil {
            didBootstrap = true
            return
        }
        let linkActivity = hadPendingLink || deepLinkSequence != linkSequenceAtStart
        if pendingDeepLink != nil || linkActivity {
            resolvePendingDeepLink()
            if conversation != nil {
                didBootstrap = true
                return
            }
            if pendingDeepLink != nil {
                didBootstrap = true
                return
            }
            if linkActivity {
                pendingDeepLink = nil
                didBootstrap = true
                rootState = .ready
                return
            }
        }

        let sessions = bridge?.sessionRows ?? []
        // Policy A is Core's landing decision: a running or confirming last
        // session on the active Host opens directly. Fixture scenarios keep
        // their deterministic open behavior below.
        if !environment.usesFixtures,
           let landed = AppRuntime.landingConversation(
               landing: bridge?.shell?.landing,
               hostId: host.hostId,
               lastSession: bridge?.shell?.lastSession
           ) {
            openConversation(
                hostId: host.hostId,
                sessionId: landed.sessionId,
                title: landed.title
            )
            return
        }
        guard !sessions.isEmpty else {
            pendingDeepLink = nil
            rootState = .empty(.noSessions)
            return
        }
        didBootstrap = true
        if environment.scenario.entry == .sessionSwitcher {
            rootState = .ready
            return
        }
        if environment.usesFixtures {
            let restored = bridge?.shell?.lastSession
            let session = sessions.first(where: {
                restored?.hostId == host.hostId && $0.sessionId == restored?.sessionId
            }) ?? sessions[0]
            openConversation(hostId: host.hostId, session: session)
            return
        }
        rootState = .ready
    }

    /// Deep-link / push-notification entry point. Routes directly to the target
    /// host and session, overriding the default cold-start landing.
    func handleDeepLink(_ target: DeepLinkTarget) {
        guard !isRevoked else { return }
        deepLinkSequence &+= 1
        pendingDeepLink = target
        guard isPaired else { return }
        resolvePendingDeepLink()
    }

    /// Consume the single pending deep-link target once the Host list is
    /// authoritative for the current activation. A target missing from an
    /// in-flight list stays pending so the completing load can resolve it.
    func resolvePendingDeepLink() {
        guard !isRevoked, isPaired, let target = pendingDeepLink,
              case let .openSession(hostId, sessionId, _) = target,
              let bridge
        else { return }
        guard bridge.hostsLoadStatus != .loading else { return }
        guard bridge.hosts.contains(where: { $0.hostId == hostId }) else {
            // The published Host projection is the evidence that the target is
            // absent: a cache-first or authoritative list that has arrived and
            // does not contain the Host discards the link. An explicit load that
            // failed with no rows also settles it.
            if !bridge.hosts.isEmpty || bridge.hostsLoadStatus == .failed {
                pendingDeepLink = nil
            }
            return
        }
        let title = bridge.sessionRows.first(where: {
            $0.hostId == hostId && $0.sessionId == sessionId
        })?.title ?? ""
        pendingDeepLink = nil
        openConversation(hostId: hostId, sessionId: sessionId, title: title)
    }

    func retryLaunch() async {
        // A blocked root (failed / upgrade required) can own an open
        // conversation from before the failure. Bootstrap only restores when
        // none is open, so a retry that keeps the stale conversation would be
        // a no-op; drop it before re-attempting the authoritative load.
        if conversation != nil {
            bridge?.closeConversation()
            conversation = nil
        }
        didBootstrap = false
        // A pairing-time incompatibility leaves the runtime unpaired, where
        // `bootstrapConversation` cannot run. A fresh launch restore re-reads
        // the authoritative access/shell state instead: it re-enters the
        // welcome/pairing root when the Host is compatible again, and only
        // re-presents the upgrade surface when it is not.
        if !isPaired {
            didFinishLaunchRestore = false
            await launchRestore()
            return
        }
        await bootstrapConversation()
    }

    /// Single recovery entry for a root blocked on launch (failed / upgrade
    /// required). `RootChromeViews` routes the upgrade placeholder here instead
    /// of calling the launch internals inline, so the wire from the button to
    /// the recovery path is one named seam.
    func retryBlockedRoot() async {
        await retryLaunch()
    }

    @discardableResult
    func retryConfiguration() async -> Bool {
        guard !environment.usesFixtures, !isSwitchingInstance else {
            return environment.configuration != nil
        }
        isSwitchingInstance = true
        defer { isSwitchingInstance = false }
        discardStandalonePairingSession()
        let rootDir = environment.dataDirectory
        let config: AppConfigurationStore
        do {
            config = try AppComposition.makeConfigurationStore(dataDirectory: rootDir)
        } catch {
            appLog.log(
                .error,
                .runtime,
                "app.configuration.failed",
                fields: ["stage": "retry", "code": error.appErrorCode.rawValue]
            )
            return false
        }
        let active = config.activeInstance
        var newBridge: AppStateBridge?
        var nextBootstrapError: AppErrorCode?
        do {
            newBridge = try await environment.makeBridge(for: active)
        } catch {
            nextBootstrapError = error.appErrorCode
            appLog.log(
                .error,
                .runtime,
                "app.bridge.failed",
                fields: ["stage": "retry", "code": error.appErrorCode.rawValue]
            )
        }
        let options = self.options
        let diagnosticSink = CoreDiagnosticBridge(log: appLog)
        environment = AppEnvironment(
            appVersion: environment.appVersion,
            dataDirectory: rootDir,
            scenario: environment.scenario,
            clock: environment.clock,
            uuid: environment.uuid,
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
            backgroundExecution: environment.backgroundExecution
        )
        bridge?.closeConversation()
        bridge?.stopHostMonitor()
        activationGeneration &+= 1
        lifecycleEpoch &+= 1
        let generation = activationGeneration
        clearActivationScopedPresentation()
        bridge = newBridge
        bootstrapError = nextBootstrapError
        activeInstance = active
        dataDirectory = rootDir
        didFinishLaunchRestore = false
        rootState = .restoring
        reasoningVisible = config.reasoningVisible
        defaultRunningDelivery = config.defaultRunningDelivery
        conversation = nil
        didBootstrap = false
        refreshPairedState()
        revokedOverride = nil
        prefersInvitationAfterDeviceReset = false
        applySelectedHost(
            newBridge?.shell?.landing.pairedActiveHostId
                ?? newBridge?.shell?.lastSession?.hostId
                ?? newBridge?.shell?.defaultHost
        )
        forwardDefaultRunningDelivery()
        rebuildActivationModels(for: active, bridge: newBridge)
        await launchRestore()
        reconcileSceneAfterRuntimeReplacement(generation: generation)
        return true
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
        guard !isRevoked, isPaired, !isAccessBlocked else { return }
        bridge?.shellInstanceDirectory = AppStorageLocations.shellInstanceDirectory(
            for: activeInstance,
            rootDirectory: environment.dataDirectory,
            fileManager: fileManager
        )
        let next = ActiveConversation(
            hostId: hostId,
            sessionId: sessionId,
            title: title
        )
        let alreadyOpen = conversation?.hostId == hostId
            && conversation?.sessionId == sessionId
            && bridge?.openHostId == hostId
            && bridge?.openSessionId == sessionId
            && bridge?.conversation?.status != .failed
        conversation = next
        applySelectedHost(hostId)
        isOfflineCached = (bridge?.sessionList?.showingCached ?? false) && bridge?.sessionHostId == hostId
        dismissSheet()
        rootState = .ready
        // A runtime replaced while backgrounded performs launch restore, but
        // the watch must stay stopped until the ordered foreground resume; the
        // resume opens the selected conversation by identity.
        if !alreadyOpen {
            if scene.defersObservationStart {
                deferredForegroundOpen = next
            } else {
                bridge?.startOpeningConversation(
                    hostId: hostId,
                    sessionId: sessionId,
                    title: title
                )
            }
        }
    }

    func closeConversation() {
        conversation = nil
        deferredForegroundOpen = nil
        bridge?.closeConversation()
    }

    /// The cached marker belongs to the active conversation, never to another
    /// session whose details happen to be inspected at the same time.
    func isCachedConversation(hostId: String, sessionId: String) -> Bool {
        isOfflineCached
            && conversation?.hostId == hostId
            && conversation?.sessionId == sessionId
    }

    func refreshSwitcher() async {
        guard !isRevoked else { return }
        let generation = activationGeneration
        await bridge?.loadHosts()
        guard generation == activationGeneration, let bridge else { return }
        if let access = bridge.shell?.access {
            applyCoreAccess(access)
        }
        guard !isAccessBlocked else { return }
        refreshPairedState()
        if !isPaired {
            closeConversation()
            if router.presented == .settings {
                router.dismiss()
            }
            return
        }
        // Ownership: bootstrap owns the first Host and session load for an
        // activation. The list can refresh the Host list here, but it must not
        // start a competing session load while bootstrap is still running.
        guard !isBootstrapInFlight else { return }
        resolvePendingDeepLink()
        let hosts = bridge.hosts
        let selected = selectedHostId.flatMap { id in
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
        applySelectedHost(hostId)
        if let active = conversation,
           !hosts.contains(where: { $0.hostId == active.hostId }) {
            closeConversation()
            rootState = hosts.isEmpty ? .empty(.noHosts) : .ready
        }
        guard let hostId else {
            rootState = .empty(.noHosts)
            return
        }
        await loadSessionsForRuntime(hostId: hostId)
        guard generation == activationGeneration else { return }
        bridge.refresh(.shell)
        if let access = bridge.shell?.access {
            applyCoreAccess(access)
        }
        guard !isAccessBlocked else { return }
        refreshPairedState()
        if !isPaired {
            closeConversation()
            if router.presented == .settings {
                router.dismiss()
            }
            return
        }
        rootState = Self.rootStateAfterHostSwitch(
            current: rootState,
            conversationOpen: conversation != nil,
            hostsEmpty: bridge.hosts.isEmpty,
            hostHasSessions: !bridge.sessionRows.isEmpty
        )
        isOfflineCached = (bridge.sessionList?.showingCached ?? false)
            && bridge.sessionHostId == conversation?.hostId
    }

    /// Re-project the root placeholder once a Host switch has loaded the new
    /// Host's session list. The sidebar and the detail column must agree even
    /// when no conversation is open, so a stale `.empty(.noSessions)` cannot
    /// outlive the Host that produced it. Blocking or in-flight root states
    /// keep their own meaning.
    nonisolated static func rootStateAfterHostSwitch(
        current: RootState,
        conversationOpen: Bool,
        hostsEmpty: Bool,
        hostHasSessions: Bool
    ) -> RootState {
        // An open conversation owns the detail column; its placeholder is not
        // what the user sees.
        guard !conversationOpen else { return current }
        switch current {
        case .revoked, .upgradeRequired, .restoring:
            return current
        case .ready, .empty, .failed:
            if hostsEmpty { return .empty(.noHosts) }
            return hostHasSessions ? .ready : .empty(.noSessions)
        }
    }

    func selectHostInSwitcher(_ hostId: String) async {
        let generation = activationGeneration
        guard isPaired, !isBootstrapInFlight,
              (bridge?.hosts ?? []).contains(where: { $0.hostId == hostId })
        else { return }
        applySelectedHost(hostId)
        await loadSessionsForRuntime(hostId: hostId)
        guard generation == activationGeneration, let bridge else { return }
        bridge.refresh(.shell)
        if let access = bridge.shell?.access {
            applyCoreAccess(access)
        }
        rootState = Self.rootStateAfterHostSwitch(
            current: rootState,
            conversationOpen: conversation != nil,
            hostsEmpty: bridge.hosts.isEmpty,
            hostHasSessions: !bridge.sessionRows.isEmpty
        )
    }

    func finishPairing(hostId: String) {
        guard !isRevoked else { return }
        bridge?.closeConversation()
        conversation = nil
        bootstrapEpoch &+= 1
        bootstrappingGeneration = nil
        bootstrappingEpoch = nil
        refreshPairedState(overriding: true)
        prefersInvitationAfterDeviceReset = false
        applySelectedHost(hostId)
        didBootstrap = false
        dismissSheet()
        Task { await bootstrapConversation() }
    }

    /// Single identity-exit transition for device reset, Cloud sign-out and
    /// revocation. Every exit clears the same identity-scoped state; the
    /// parameters carry the intentional differences:
    /// - `forcing`: a device reset runs even when the runtime is already revoked
    ///   (the user is forgetting a revoked device), while sign-out and
    ///   revocation stay idempotent no-ops then.
    /// - `rootState`: reset and sign-out route back through `.restoring` so the
    ///   unpaired/welcome root decides what comes next; revocation is terminal.
    /// - `prefersInvitation`: a Standalone reset prefers the invitation root,
    ///   sign-out clears the flag, revocation leaves it unchanged.
    private func endIdentitySession(
        rootState: RootState,
        prefersInvitation: Bool?,
        forcing: Bool
    ) {
        // Files, cached message bodies and decoded pixels belong to the identity
        // that fetched them, so an idempotent exit still clears them.
        clearIdentityScopedFiles()
        // `isRevoked` also reflects Core's landing projection, which may already
        // report the revocation before this exit runs; the local terminal state
        // is the one that makes a second exit idempotent.
        let alreadyEndedForRevocation = revokedOverride == true
            || self.rootState == .revoked
        guard forcing || !alreadyEndedForRevocation else { return }
        lifecycleEpoch &+= 1
        notice = nil
        bridge?.closeConversation()
        bridge?.stopHostMonitor()
        conversation = nil
        deferredForegroundOpen = nil
        pendingDeepLink = nil
        discardStandalonePairingSession()
        applySelectedHost(nil)
        isOfflineCached = false
        refreshPairedState(overriding: false)
        revocationForgetError = nil
        if let prefersInvitation {
            prefersInvitationAfterDeviceReset = prefersInvitation
        }
        revokedOverride = rootState == .revoked ? true : false
        self.rootState = rootState
        didBootstrap = false
        bootstrapEpoch &+= 1
        bootstrappingGeneration = nil
        bootstrappingEpoch = nil
        dismissOwnedSheets()
        dismissSheet()
    }

    func deviceDidReset() {
        // A reset can only route into the Standalone pairing root from
        // Standalone. A Cloud instance returns to the account welcome/directory
        // root.
        endIdentitySession(
            rootState: .restoring,
            prefersInvitation: activeInstance?.isStandalone == true,
            forcing: true
        )
    }

    func cloudDidSignOut() {
        endIdentitySession(rootState: .restoring, prefersInvitation: false, forcing: false)
    }

    func enterRevoked() {
        endIdentitySession(rootState: .revoked, prefersInvitation: nil, forcing: false)
    }

    /// Project Core's authoritative shell access state into the single root
    /// lifecycle state. `.none` is a no-op: repair and reset flows own recovery.
    func applyCoreAccess(_ access: AccessState) {
        switch access {
        case .revoked:
            enterRevoked()
        case .upgradeRequired(let error):
            rootState = .upgradeRequired(AppStateBridge.appErrorCode(error.code))
        case .none:
            break
        }
    }

    /// One explicit transition for an access failure Core cannot observe as a
    /// dispatch error: the asynchronous Standalone pairing outcome.
    func applyUnobservedAccessFailure(_ code: AppErrorCode) {
        switch code {
        case .revoked:
            enterRevoked()
        case .protocolVersionIncompatible:
            rootState = .upgradeRequired(code)
        default:
            break
        }
    }

    /// Reconcile the app when Core's authoritative shell reports that the
    /// Cloud session or Host pairing ended outside an explicit local action.
    ///
    /// A 401 discovered by any shell refresh (account disable, revoked or
    /// expired session, removed installation) and a remote forget can change
    /// Core's auth without the Cloud model or runtime taking part, for example
    /// the Settings overview refresh or a pull-to-refresh. Leaving the paired
    /// root in place would strand the user on a workbench whose Hosts are
    /// already gone, so end the local session and route back to the account
    /// root. Explicit transitions (sign-out, Settings device actions, Forget
    /// on the revoked screen, launch restore) own their own reset and are
    /// guarded out here.
    private var canReconcileShellChange: Bool {
        didFinishLaunchRestore
            && !isRevoked
            && !isAccessBlocked
            && !isSwitchingInstance
    }

    /// Reconcile the live root and the Cloud presentation with Core's latest
    /// pushed snapshot. The cold start no longer polls or re-reads after leaving
    /// the restoring state: the authoritative shell, the Cloud directory and the
    /// session page arrive through this hook.
    func projectionDidChange() {
        guard let bridge else { return }
        reconcileLandingProjection()
        reconcilePairingProjection()
        if let cloud = cloudSignIn {
            if cloud.phase == .signedOut,
               didFinishLaunchRestore,
               let account = bridge.shellCloudAccount {
                let generation = activationGeneration
                Task { @MainActor [weak self] in
                    guard let self, self.activationGeneration == generation else { return }
                    await cloud.applyShellRestore(
                        account: account,
                        logoutPending: bridge.shell?.cloud.logoutPending ?? false,
                        directory: bridge.shellCloudHosts,
                        allowAutoRoute: false
                    )
                }
            } else {
                cloud.applyShellDirectory(bridge.shellCloudHosts)
            }
        }
        guard didFinishLaunchRestore, !isRevoked, !isAccessBlocked else { return }
        resolvePendingDeepLink()
        // The cached projection can report an empty root before the ordered
        // bootstrap branch lands its rows; upgrade that placeholder in place.
        guard conversation == nil else { return }
        switch rootState {
        case .empty(.noHosts) where !bridge.hosts.isEmpty,
             .empty(.noSessions) where !bridge.sessionRows.isEmpty:
            rootState = .ready
        default:
            break
        }
    }

    /// Reconcile the shell-owned overrides with Core's pushed landing
    /// projection so they cannot drift from Core.
    private func reconcileLandingProjection() {
        guard let bridge else { return }
        if let override = pairedProjectionOverride,
           let projected = bridge.shell?.landing.isPairedLanding,
           projected == override {
            pairedProjectionOverride = nil
        }
        if let override = revokedOverride,
           let projected = bridge.shell?.landing.isRevokedLanding,
           projected == override {
            revokedOverride = nil
        }
        // The transient UI Host selection must stay a valid Host. Core's landing
        // is the fallback when the selected Host disappeared.
        if let selected = selectedHostId,
           !bridge.hosts.contains(where: { $0.hostId == selected }) {
            applySelectedHost(
                bridge.shell?.landing.pairedActiveHostId
                    ?? bridge.hosts.first?.hostId
            )
        }
    }

    /// Reconcile the Standalone pairing flow with Core's projection.
    ///
    /// Core owns the attempt, so a confirmed Host or a terminal failure arrives
    /// as a shell projection instead of a model callback. The flow model turns
    /// that into presentation and reports the terminal event; the runtime owns
    /// the activation commit and the access lifecycle.
    func reconcilePairingProjection() {
        // The open container can own a temporary in-memory Standalone bridge on
        // Cloud; its projection is the authoritative pairing section there.
        guard let pairingBridge = standaloneFlowSession?.bridge ?? bridge else { return }
        guard let outcome = pairingBridge.shell?.pairing.outcome else {
            // A new attempt clears the projection; allow the next failure to be
            // acted on again.
            handledPairingOutcomeSignature = nil
            return
        }
        if let session = standaloneFlowSession,
           let event = session.model.applyPairingProjection() {
            switch event {
            case let .completed(hostId):
                handledPairingOutcomeSignature = nil
                completedStandalonePairing(hostId: hostId)
                return
            case .failed:
                break
            }
        }
        applyPairingAccessFailure(outcome)
    }

    /// Terminal pairing failures Core cannot observe as a dispatch error map
    /// onto the access lifecycle. The comparison against the signature keeps one
    /// retained projection from re-entering the state on every refresh.
    private func applyPairingAccessFailure(_ outcome: AppPairingOutcome) {
        let signature = "\(outcome.code ?? ""):\(outcome.failure.map { String(describing: $0) } ?? "")"
        guard signature != handledPairingOutcomeSignature else { return }
        handledPairingOutcomeSignature = signature
        switch outcome.failure {
        case .revoked:
            applyUnobservedAccessFailure(.revoked)
        case .protocolVersionIncompatible:
            applyUnobservedAccessFailure(.protocolVersionIncompatible)
        default:
            break
        }
    }

    func shellAuthDidChange(_ auth: AuthState) {
        guard canReconcileShellChange, !settings.isBusy else { return }
        if let cloud = cloudSignIn {
            guard !cloud.isSigningOut else { return }
            switch auth {
            case .signedOut:
                guard isPaired || cloud.phase.isSignedIn else { return }
                cloud.markSignedOutLocally(
                    pending: bridge?.shell?.cloud.logoutPending ?? false
                )
                cloudDidSignOut()
            case .signedIn:
                // The account survives, but this installation no longer has a
                // paired Host (for example another generation removed it).
                guard isPaired else { return }
                cloudDidSignOut()
                Task { [weak self] in await self?.cloudSignIn?.refreshDirectory() }
            case .paired, .unknown:
                break
            @unknown default:
                break
            }
            return
        }
        if isPaired, auth == .signedOut, activeInstance?.isStandalone == true {
            // The Standalone pairing ended remotely; route to invitation.
            deviceDidReset()
        }
    }

    /// Present a result the user must still decide on after the originating
    /// surface is gone. One notice is live at a time; a newer result replaces
    /// the older one.
    func presentNotice(_ notice: AppNotice) {
        self.notice = notice
    }

    func dismissNotice() {
        notice = nil
    }

    /// Open the session named by a retained create/fork result, then clear the
    /// notice so it cannot reprompt after the user acted on it.
    func openNoticeSession() {
        guard case let .sessionCreated(hostId, sessionId, title) = notice else { return }
        notice = nil
        guard isPaired, !isAccessBlocked else { return }
        openConversation(hostId: hostId, sessionId: sessionId, title: title ?? "")
    }

    func beginRepairAfterRevocation() {
        guard activeInstance?.isStandalone == true else { return }
        // Core keeps ShellSnapshot.access until an authoritative healthy load
        // or a confirmed pairing clears it. Repair therefore resets the local
        // root and relies on the pairing flow to clear Core's retained access
        // state; a revoked pairing outcome re-enters revoked through the
        // runtime's access handler before pairing succeeds.
        rootState = .restoring
        revokedOverride = false
        refreshPairedState(overriding: false)
        revocationForgetError = nil
        prefersInvitationAfterDeviceReset = true
        dismissSheet()
    }

    func forgetAfterRevocation() async {
        revocationForgetError = nil
        let generation = activationGeneration
        guard let bridge else {
            deviceDidReset()
            return
        }
        let isStandalone = activeInstance?.isStandalone == true
        do {
            // A revoked Cloud installation keeps its Cloud account: only the
            // local pairing and revoked block are cleared so the user returns
            // to the signed-in directory. Standalone still forgets the remote
            // pairing so the Host releases this device.
            if isStandalone {
                try await bridge.forgetDevice()
            } else {
                try await bridge.forgetLocalDevice()
            }
            guard generation == activationGeneration else { return }
            revocationForgetError = nil
            deviceDidReset()
            if !isStandalone {
                // Core keeps the signed-in Cloud account after a local
                // identity reset. Restore it from that authoritative state so
                // Forget returns to the directory instead of a welcome screen
                // carrying the stale revoked error, and so stale directory
                // rows cannot outlive the pairing they described.
                await cloudSignIn?.resumeAfterDeviceReset()
            }
        } catch {
            guard generation == activationGeneration else { return }
            revocationForgetError = error.appErrorCode
        }
    }

    @discardableResult
    func setReasoningVisible(_ visible: Bool) -> AppErrorCode? {
        let previous = reasoningVisible
        reasoningVisible = visible
        if let config = environment.configuration {
            do {
                _ = try config.setReasoningVisible(visible)
            } catch {
                reasoningVisible = previous
                return error.appErrorCode
            }
        }
        return nil
    }

    @discardableResult
    func setDefaultRunningDelivery(_ delivery: AppDeliveryChoice) -> AppErrorCode? {
        let previous = defaultRunningDelivery
        defaultRunningDelivery = delivery
        if let config = environment.configuration {
            do {
                _ = try config.setDefaultRunningDelivery(delivery)
            } catch {
                defaultRunningDelivery = previous
                return error.appErrorCode
            }
        }
        forwardDefaultRunningDelivery()
        return nil
    }

    /// Forward the shell-owned running-delivery preference into Core.
    ///
    /// The shell reads `app.toml`; Core never does. The preference is
    /// instance-level Core state, so every bridge activation re-dispatches it
    /// here (cold start, configuration retry, instance switch and fixture
    /// scenario) exactly as a Settings change does.
    func forwardDefaultRunningDelivery() {
        guard let bridge else { return }
        let delivery = defaultRunningDelivery
        Task { await bridge.setDefaultRunningDelivery(delivery) }
    }

    func signOutCloud() async {
        await cloudSignIn?.signOut()
    }

    /// Invitation pairing exists only in Standalone mode. Cloud computers are
    /// authorized by signing in with the same account on the desktop Hub.
    func openManualPairing() {
        guard !isRevoked else {
            appLog.log(.notice, .pairing, "pairing.manualPairingIgnored")
            return
        }
        guard activeInstance?.isStandalone == true else {
            appLog.log(.notice, .pairing, "pairing.manualPairingIgnored")
            return
        }
        // An unpaired Standalone instance renders the scanning container as its
        // root; a paired one adds another computer through the same container
        // presented as a sheet.
        if !isPaired {
            Task { await openStandalonePairingRoot() }
            return
        }
        openStandalonePairingFlow()
    }

    func dismissSheet() {
        router.dismiss()
    }

    /// Dismiss the sheets `RootView` owns. Router routes are dismissed by
    /// `dismissSheet`; this covers presentation whose content carries
    /// identity-scoped session data (details, create) and must not survive the
    /// identity that opened it.
    func dismissOwnedSheets() {
        presentation.dismissOwnedSheets()
    }

    @discardableResult
    func scenePhaseDidChange(_ phase: AppScenePhase) -> Task<Void, Never> {
        scenePhase = phase
        guard let transition = scene.accept(phase) else {
            // A duplicate notification must not run any side effect twice.
            // The pending transition keeps owning its work.
            return sceneTransitionTask ?? Task {}
        }
        let activation = activationGeneration
        let backgroundExecution = environment.backgroundExecution
        // Request the bounded OS assertion synchronously, before any await, so
        // the serialized suspension work is covered even though the returned
        // task is not retained by the view.
        let assertion: BackgroundExecutionAssertion?
        if transition.phase == .background {
            switch backgroundExecution.beginBackgroundAssertion(
                name: "com.whalerein.ios.scene.background",
                expiration: { [weak self] in
                    self?.backgroundAssertionDidExpire()
                }
            ) {
            case .granted(let granted):
                assertion = granted
            case .denied:
                // iOS refused a bounded window, so no assertion and no
                // expiration handler exist. Record the denial so a suspension
                // without the usual teardown guarantee is diagnosable; the
                // ordered teardown below still runs on a best-effort basis.
                appLog.log(
                    .notice,
                    .runtime,
                    "scene.background.denied",
                    fields: ["stage": "background", "outcome": "assertion_denied"]
                )
                assertion = nil
            }
        } else {
            assertion = nil
        }
        let previous = sceneTransitionTask
        let task = Task { [weak self] in
            defer {
                if let assertion {
                    backgroundExecution.endBackgroundAssertion(assertion)
                }
            }
            // Serialize transitions: the async half of an older notification
            // completes before the next accepted one starts.
            await previous?.value
            guard let self, self.activationGeneration == activation else { return }
            await self.performSceneTransition(transition)
        }
        sceneTransitionTask = task
        return task
    }

    /// OS ran out the background assertion window. The provider has already
    /// ended the assertion; the ordered work may still settle if the process
    /// gets more time, but the runtime does not claim durability beyond the
    /// window and records the overrun in the redacted app log.
    private func backgroundAssertionDidExpire() {
        appLog.log(
            .notice,
            .runtime,
            "scene.background.expired",
            fields: ["stage": "background", "outcome": "assertion_expired"]
        )
    }

    /// Async half of one accepted transition. Background suspension always
    /// runs inside the bounded background assertion, even when a newer
    /// notification superseded it, because losing the draft flush or leaving
    /// the watch running would weaken the suspension guarantee. The assertion
    /// window is bounded by iOS; expiration ends it and may suspend the process
    /// before a 60-second Core dispatch settles. A foreground resume is only
    /// started by the newest transition.
    private func performSceneTransition(_ transition: AppSceneLifecycle.Transition) async {
        switch transition.phase {
        case .inactive:
            break
        case .background:
            let activation = activationGeneration
            await appLog.flushPending()
            guard activationGeneration == activation else { return }
            let bridge = self.bridge
            await bridge?.pauseConversation()
            await bridge?.stopHostMonitorAndWait()
        case .active:
            if transition.resumesObservation {
                resumeAfterBackground(transition)
            }
            // A path change received while inactive or while the resume
            // reconnect was in flight was recorded, not consumed. Replay it
            // once the active resume has settled (or immediately for
            // an inactive -> active transition, which has no resume step).
            guard scene.isCurrent(transition) else { return }
            await reconcileDeferredNetworkPathChange()
        }
    }

    /// One foreground resume. It is a silent background reconnect: the scene is
    /// marked resumed immediately and Core's `Resume` action restarts the Host
    /// monitor, reloads the current Host's sessions and reattaches the paused
    /// conversation without a blocking read. The shell only opens a conversation
    /// itself when a runtime replacement happened while the scene was suspended,
    /// because that replacement's Core has no paused conversation.
    private func resumeAfterBackground(_ transition: AppSceneLifecycle.Transition) {
        guard scene.isCurrent(transition) else { return }
        guard isPaired, !isRevoked else {
            completeBackgroundResume(transition)
            return
        }
        completeBackgroundResume(transition)
        guard scene.isCurrent(transition) else { return }
        #if DEBUG
        if let probe = sceneResumeProbe {
            Task { await probe() }
        }
        #endif
        bridge?.dispatchIgnoringFailure(.resume)
        openDeferredForegroundConversationIfNeeded()
    }

    /// Open the conversation whose watch a runtime replacement deferred while
    /// the scene was suspended.
    ///
    /// Core now owns the normal background-pause reconnect, so this only covers
    /// the replacement case: the new Core started with no paused conversation and
    /// the shell remembered the conversation it could not start watching yet.
    private func openDeferredForegroundConversationIfNeeded() {
        guard let bridge, let active = deferredForegroundOpen else { return }
        deferredForegroundOpen = nil
        guard bridge.host(active.hostId) != nil else { return }
        let generation = activationGeneration
        Task { @MainActor [weak self] in
            guard let self, self.activationGeneration == generation else { return }
            await bridge.openConversation(
                hostId: active.hostId,
                sessionId: active.sessionId,
                title: active.title
            )
        }
    }

    /// Ends one background suspension, but only while this transition is still
    /// the newest. A newer background or inactive notification keeps the
    /// observation suspended for its own resume.
    private func completeBackgroundResume(_ transition: AppSceneLifecycle.Transition) {
        guard scene.isCurrent(transition) else { return }
        scene.observationDidResume()
    }

    /// A replacement has already run launch restore against its new bridge,
    /// which is the resume for that generation. Resolve a foreground resume
    /// queued for the old runtime so the scene does not stay suspended until
    /// another background-to-active cycle. A newer replacement owns its own
    /// reconciliation.
    private func reconcileSceneAfterRuntimeReplacement(generation: UInt64) {
        guard activationGeneration == generation else { return }
        _ = scene.reconcileAfterRuntimeReplacement()
    }

    func handleScenePhase(_ phase: AppScenePhase) async {
        await scenePhaseDidChange(phase).value
    }

    /// Observe iOS network path transitions (e.g. Wi-Fi <-> Cellular or offline
    /// recovery) so foreground WebSocket connections do not wait for keepalive
    /// timeout. The scene lifecycle owns suspension and resume, so callbacks
    /// only record the newest desired path; reconnects run while the scene is
    /// active and resumed, and a change deferred by an inactive scene or an
    /// in-flight resume is replayed when observation becomes active again.
    func startNetworkPathMonitor() {
        guard pathMonitor == nil else { return }
        let monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { [weak self] path in
            let satisfied = path.status == .satisfied
            let signature = path.availableInterfaces
                .map { "\($0.type)" }
                .sorted()
                .joined(separator: ",")
            Task { @MainActor [weak self] in
                await self?.handleNetworkPathChange(
                    isSatisfied: satisfied,
                    interfaceSignature: signature
                )
            }
        }
        pathMonitor = monitor
        monitor.start(queue: DispatchQueue(label: "com.whalerein.ios.network-path"))
    }

    /// Handle one path update. Callbacks only record the newest desired
    /// signature and intent epoch; a single MainActor drain reconciles it, so
    /// overlapping callbacks cannot commit signatures out of order.
    func handleNetworkPathChange(isSatisfied: Bool, interfaceSignature: String) async {
        let nextSignature = isSatisfied ? interfaceSignature : "unsatisfied"
        networkPathIntentEpoch &+= 1
        // First observation while the scene is active is a baseline, not a
        // change. First observation while deferred stays pending so returning
        // to active can reconcile it (there is no earlier baseline to compare).
        if lastNetworkPathSignature == nil,
           pendingNetworkPathSignature == nil,
           networkPathDrainTask == nil,
           scene.isActiveAndResumed {
            lastNetworkPathSignature = nextSignature
            return
        }
        pendingNetworkPathSignature = nextSignature
        // The drain already in flight owns this callback: it will re-read the
        // newest pending signature after its current await. Do not block the
        // monitor callback behind that gated reconnect.
        guard networkPathDrainTask == nil else { return }
        await drainPendingNetworkPathChanges()
    }

    /// Replay a path change that arrived while the scene was inactive or a
    /// foreground resume reconnect was still in flight. Called after an active
    /// transition, once the ordered resume (if any) has exposed observation.
    func reconcileDeferredNetworkPathChange() async {
        guard pendingNetworkPathSignature != nil || networkPathDrainTask != nil else { return }
        await drainPendingNetworkPathChanges()
    }

    /// Keep at most one drain alive. A callback arriving while the worker is
    /// awaiting a reconnect updates pending intent; the worker re-reads it
    /// after the await. The outer loop also picks up a callback that landed as
    /// the previous worker was finishing, so no newest intent is left behind.
    private func drainPendingNetworkPathChanges() async {
        while scene.isActiveAndResumed,
              pendingNetworkPathSignature != nil || networkPathDrainTask != nil {
            if let running = networkPathDrainTask {
                await running.value
                if networkPathDrainTask == running {
                    networkPathDrainTask = nil
                }
                continue
            }
            let task = Task { [weak self] in
                guard let self else { return }
                await self.processPendingNetworkPathChanges()
            }
            networkPathDrainTask = task
            await task.value
            if networkPathDrainTask == task {
                networkPathDrainTask = nil
            }
        }
    }

    /// Process the newest pending intent serially. The signature is committed
    /// only after the awaited reconnect settles and only if no newer callback
    /// arrived while it was in flight; a stale completion never overwrites a
    /// newer path. Offline/revoked/unpaired changes are recorded as seen
    /// without a reconnect.
    private func processPendingNetworkPathChanges() async {
        while scene.isActiveAndResumed, let desired = pendingNetworkPathSignature {
            pendingNetworkPathSignature = nil
            let epoch = networkPathIntentEpoch
            let previous = lastNetworkPathSignature
            if desired == previous {
                lastNetworkPathSignature = desired
                continue
            }
            guard desired != "unsatisfied",
                  !isRevoked,
                  isPaired,
                  let bridge else {
                lastNetworkPathSignature = desired
                continue
            }
            // A satisfied path is a real transition (the first observation is
            // recorded as the baseline above and never reaches here). Tell Core
            // so a reconnect sleeping on its backoff starts now; the dispatch is
            // idempotent and performs no network I/O. Core also reattaches the
            // paused open conversation, so the shell does not reconnect it.
            bridge.dispatchIgnoringFailure(.networkRestored)
            let hostIds = bridge.hosts.map(\.hostId)
            if !hostIds.isEmpty {
                bridge.startHostMonitor(hostIds: hostIds)
            }
            if conversation != nil {
                #if DEBUG
                if let probe = networkPathReconnectProbe {
                    await probe()
                }
                #endif
            }
            // Re-read the newest intent after the await. A completion that is
            // no longer the newest must not overwrite the newer signature.
            if networkPathIntentEpoch != epoch {
                if pendingNetworkPathSignature == desired {
                    pendingNetworkPathSignature = nil
                    lastNetworkPathSignature = desired
                }
                continue
            }
            lastNetworkPathSignature = desired
        }
    }

    func handleOpenURL(_ url: URL) async {
        guard !isRevoked else { return }
        let generation = activationGeneration
        if CloudSignInModel.isCloudCallback(url) {
            guard generation == activationGeneration else { return }
            await cloudSignIn?.receiveCallback(url)
            return
        }
        guard InvitationParser.isPairingRoute(url) else {
            appLog.log(.notice, .pairing, "pairing.nonPairingLinkIgnored")
            return
        }
        guard generation == activationGeneration else { return }
        // An open container receives the link on its own pairing model, which
        // queues it while another pairing step is in flight.
        if let session = standaloneFlowSession {
            presentation.showsStandalonePairing = true
            await session.model.handleOpenURL(url)
            return
        }
        // An unpaired Standalone instance renders the container as its root; the
        // link goes to that same flow without opening a modal surface.
        if activeInstance?.isStandalone == true, !isPaired {
            _ = await beginStandalonePairingFlow(initialURL: url, presentation: .root)
            return
        }
        // Every other case enters the pairing container. On Cloud the persisted
        // active instance is untouched and the container holds a temporary
        // in-memory Standalone bridge.
        _ = await beginStandalonePairingFlow(initialURL: url)
    }

    // MARK: - Instance CA & Local configuration

    func enableLocal(pem: String) async -> AppErrorCode? {
        guard let config = environment.configuration else { return .configuration }
        do {
            _ = try config.enableLocal(pem: pem)
            return await switchInstance(id: "cloud-local")
        } catch {
            return error.appErrorCode
        }
    }

    func removeLocalCA() async -> AppErrorCode? {
        guard let config = environment.configuration else { return .configuration }
        if activeInstance?.id == "cloud-local" {
            guard let target = config.instances.first(where: { $0.id != "cloud-local" }) else {
                return .configuration
            }
            if let code = await switchInstance(id: target.id) {
                return code
            }
        }
        do {
            _ = try config.removeCloudCA(instanceID: "cloud-local")
            return nil
        } catch {
            return error.appErrorCode
        }
    }

    func switchToService(_ option: AppServiceOption) async -> AppErrorCode? {
        guard let config = environment.configuration else { return .configuration }
        if option.kind == .createStaging {
            do {
                _ = try config.save(
                    AppInstanceInput(
                        id: option.id,
                        service: .cloud,
                        environment: .staging,
                        dataDirectory: "instances/\(option.id)/data",
                        standaloneCAPEM: nil
                    )
                )
            } catch {
                return error.appErrorCode
            }
        }
        return await switchInstance(id: option.id)
    }

    /// Replacement installs a new activation. Notices, pending links and
    /// pairing prompts belong to the old one and must not survive the swap.
    /// Files, decoded pixels and cached message bodies belong to the identity
    /// that fetched them. On revocation, sign-out or device reset the instance's
    /// attachment tree, the process-wide image cache and the rendered markdown
    /// cache must not outlive that identity.
    private func clearIdentityScopedFiles() {
        if let shellInstanceDirectory = bridge?.shellInstanceDirectory {
            let downloads = shellInstanceDirectory.appendingPathComponent(
                AppStorageLocations.attachmentsDirectoryName,
                isDirectory: true
            )
            try? FileManager.default.removeItem(at: downloads)
        }
        ImagePipeline.shared.purge()
        // Committed message bodies rendered by the markdown engine are user
        // content cached process-wide; they must not outlive the identity that
        // fetched them.
        StreamMarkdownEngine.purgeAll()
    }

    /// A cold launch with no signed-in Cloud account or paired Host cannot own
    /// attachment staging from an earlier identity (an account disabled or a
    /// session revoked while the app was not running, or a remote forget).
    /// Left in place, those staged files would outlive the identity that
    /// fetched them and be readable to a later identity on the same instance.
    /// Called after the authoritative shell refresh so `isPaired` reflects it.
    private func clearUnownedIdentityFilesIfNeeded() {
        guard let shell = bridge?.shell else { return }
        let ownsIdentity: Bool
        if shell.serviceKind == .cloud {
            // `signedIn`/`paired` requires a retained app session; a retained
            // account also owns its files even if the shell is between states.
            ownsIdentity = shell.auth != .signedOut || shell.cloud.account != nil
        } else {
            ownsIdentity = shell.auth != .signedOut
        }
        guard !ownsIdentity else { return }
        clearIdentityScopedFiles()
    }

    private func clearActivationScopedPresentation(preservingStandaloneFlow: Bool = false) {
        notice = nil
        // Root-owned sheets carry identity-scoped data and disappear with the
        // activation that opened them.
        presentation.dismissOwnedSheets(preservingStandalonePairing: preservingStandaloneFlow)
        if !preservingStandaloneFlow {
            standalonePairingRootError = nil
        }
        standaloneSwitchError = nil
        pendingDeepLink = nil
    }

    /// Switch the active instance. Core's `prepare` materializes the target
    /// instance config without changing `app.active_instance`, so a failed bridge
    /// open leaves the persisted selection and the running activation untouched.
    /// The selection is persisted only after a usable bridge exists.
    func switchInstance(
        id: String,
        preservingStandaloneFlow: Bool = false
    ) async -> AppErrorCode? {
        guard !isSwitchingInstance,
              let config = environment.configuration,
              config.instances.contains(where: { $0.id == id }) else {
            return .unavailable
        }
        isSwitchingInstance = true
        defer { isSwitchingInstance = false }
        let lifecycle = lifecycleEpoch
        let target: AppInstance
        do {
            target = try config.prepare(instanceID: id)
        } catch {
            return error.appErrorCode
        }
        let newBridge: AppStateBridge
        do {
            newBridge = try await environment.makeBridge(for: target)
        } catch {
            // No write happened: the previous active instance is still selected.
            return error.appErrorCode
        }
        guard lifecycle == lifecycleEpoch else { return .cancelled }
        do {
            _ = try config.activate(id: id)
        } catch {
            // Core's atomic write leaves the previous selection in place.
            return error.appErrorCode
        }
        if !preservingStandaloneFlow {
            // A user-initiated activation replacement drops the pairing container
            // with the identity it belonged to. The CA-reload path preserves it.
            discardStandalonePairingSession()
        }
        bridge?.closeConversation()
        bridge?.stopHostMonitor()
        activationGeneration &+= 1
        lifecycleEpoch &+= 1
        let generation = activationGeneration
        clearActivationScopedPresentation(preservingStandaloneFlow: preservingStandaloneFlow)
        // Rendered message bodies belong to the instance whose transcripts
        // produced them; a switch must not render them for the new instance.
        StreamMarkdownEngine.purgeAll()
        bridge = newBridge
        bootstrapError = nil
        activeInstance = target
        // The app-owned root, never Core's exclusive instance `data_dir`: this
        // value is only rendered as a developer path.
        dataDirectory = environment.dataDirectory
        didFinishLaunchRestore = false
        rootState = .restoring
        conversation = nil
        didBootstrap = false
        refreshPairedState()
        revokedOverride = nil
        prefersInvitationAfterDeviceReset = false
        applySelectedHost(
            newBridge.shell?.landing.pairedActiveHostId
                ?? newBridge.shell?.lastSession?.hostId
                ?? newBridge.shell?.defaultHost
        )
        defaultRunningDelivery = config.defaultRunningDelivery
        forwardDefaultRunningDelivery()
        rebuildActivationModels(for: target, bridge: newBridge)
        await launchRestore()
        reconcileSceneAfterRuntimeReplacement(generation: generation)
        return nil
    }

    /// Rebuild the six per-activation presentation models after the runtime
    /// replaced its bridge. Configuration retry, instance switch and fixture
    /// scenario application share this one path (a cold start uses the same
    /// `AppRuntime.makeActivationModels` builder) so their parameters cannot
    /// diverge again. Callers keep their own activation bookkeeping (generation
    /// bumps, root state, bootstrap flags); this helper owns only the models and
    /// their callbacks.
    private func rebuildActivationModels(for instance: AppInstance?, bridge: AppStateBridge?) {
        let models = AppRuntime.makeActivationModels(
            instance: instance,
            bridge: bridge,
            environment: environment,
            options: options,
            appLog: appLog
        )
        diagnostics = models.diagnostics
        settings = models.settings
        standaloneHosts = models.standaloneHosts
        accountSettings = models.accountSettings
        cloudSignIn = makeCloudSignIn(bridge: bridge, instance: instance)
        installCallbacks()
    }

    func makeCloudSignIn(
        bridge: AppStateBridge?,
        instance: AppInstance?
    ) -> CloudSignInModel? {
        guard let bridge, let instance, instance.service == .cloud else {
            return nil
        }
        let instanceId = instance.id
        let generation = activationGeneration
        return CloudSignInModel(
            service: bridge,
            fence: CloudSignInFence(
                instanceId: instanceId,
                activationGeneration: generation
            ),
            fenceIsCurrent: { [weak self] in
                self?.activationGeneration == generation && self?.activeInstance?.id == instanceId
            }
        )
    }

    #if DEBUG
    @discardableResult
    func apply(_ scenario: Scenario) async -> Bool {
        guard let newBridge = AppComposition.makeScenarioBridge(for: scenario) else {
            scenarioTransitionFailed = true
            return false
        }
        bridge?.closeConversation()
        bridge?.stopHostMonitor()
        activationGeneration &+= 1
        lifecycleEpoch &+= 1
        let generation = activationGeneration
        clearActivationScopedPresentation()
        bridge = newBridge
        conversation = nil
        didBootstrap = false
        didFinishLaunchRestore = false
        rootState = .restoring
        refreshPairedState()
        revokedOverride = nil
        applySelectedHost(
            newBridge.shell?.landing.pairedActiveHostId
                ?? newBridge.shell?.lastSession?.hostId
                ?? newBridge.shell?.defaultHost
        )
        forwardDefaultRunningDelivery()
        rebuildActivationModels(for: activeInstance, bridge: newBridge)
        await start()
        reconcileSceneAfterRuntimeReplacement(generation: generation)
        return true
    }

    func exitFixture(openDeveloperTools: Bool = false) async {
        guard let exitFixtureHandler else {
            scenarioTransitionFailed = true
            return
        }
        await exitFixtureHandler(openDeveloperTools)
    }
    #endif
}

// MARK: - Core landing consumption

extension AppRuntime {
    /// The conversation a cold launch opens directly (Policy A).
    ///
    /// Core's landing projects the session only while the retained last session
    /// belongs to the active Host, its row is present in that Host's session list
    /// and it is running or awaiting confirmation. The shell only resolves the
    /// display title; it never re-derives the policy from session rows.
    nonisolated static func landingConversation(
        landing: ShellLandingState?,
        hostId: String,
        lastSession: LastSessionRef?
    ) -> (sessionId: String, title: String)? {
        guard let session = landing?.pairedLandingSession,
              session.hostId == hostId else { return nil }
        let title = lastSession.flatMap { ref in
            ref.hostId == session.hostId && ref.sessionId == session.sessionId ? ref.title : nil
        } ?? ""
        return (session.sessionId, title)
    }
}
