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
        case .sessionSwitcher, .conversation, .invitation, .cloudSignIn, .serviceSelection: break
        }
    }

    /// Resolve the Host a cold launch should select. A Host auto-opened by the
    /// Cloud restore wins over the shell's stale last-session/default fallback;
    /// otherwise keep the established fallback order.
    static func launchHostSelection(
        autoOpenedHostId: String?,
        lastSessionHostId: String?,
        defaultHostId: String?,
        onlineHostIds: [String],
        firstHostId: String?
    ) -> String? {
        if let autoOpenedHostId, !autoOpenedHostId.isEmpty {
            return autoOpenedHostId
        }
        return lastSessionHostId ?? defaultHostId ?? onlineHostIds.first ?? firstHostId
    }

    func launchRestore() async {
        defer { didFinishLaunchRestore = true }
        let generation = activationGeneration
        var autoOpenedHostId: String?
        if let cloud = cloudSignIn {
            await cloud.restore()
            autoOpenedHostId = cloud.autoOpenedHostId
            guard generation == activationGeneration else { return }
        }
        if let bridge {
            try? await bridge.dispatch(.refreshShell)
            bridge.refresh(.shell)
            isPaired = bridge.shell?.auth == .paired
            let shell = bridge.shell
            selectedHostId = AppRuntime.launchHostSelection(
                autoOpenedHostId: autoOpenedHostId,
                lastSessionHostId: shell?.lastSession?.hostId,
                defaultHostId: shell?.defaultHost,
                onlineHostIds: shell?.hosts.filter(\.online).map(\.hostId) ?? [],
                firstHostId: shell?.hosts.first?.hostId
            )
            bridge.selectedHostId = selectedHostId
        }
        if isPaired {
            didFinishLaunchRestore = true
            await bootstrapConversation()
        }
    }

    func bootstrapConversation() async {
        let generation = activationGeneration
        guard isPaired, conversation == nil, !didBootstrap, bootstrappingGeneration != generation else { return }
        bootstrappingGeneration = generation
        rootState = .restoring
        defer {
            if bootstrappingGeneration == generation {
                bootstrappingGeneration = nil
            }
        }

        await bridge?.loadHosts()
        guard generation == activationGeneration, isPaired else { return }

        if bridge?.hostsLoadStatus == .failed, let code = bridge?.hostsLoadError {
            if code == .revoked {
                enterRevoked()
            } else if code == .protocolVersionIncompatible {
                rootState = .upgradeRequired(code)
            } else {
                rootState = .failed(code)
            }
            return
        }

        let hosts = bridge?.hosts ?? []
        guard !hosts.isEmpty else {
            rootState = .empty(.noHosts)
            return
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
        } else {
            host = hosts.first(where: { $0.hostId == selectedHostId })
                ?? hosts.first(where: { $0.hostId == bridge?.shell?.defaultHost })
                ?? hosts.first(where: { $0.online })
                ?? hosts[0]
        }
        selectedHostId = host.hostId
        bridge?.selectHost(host.hostId)

        await bridge?.loadSessions(hostId: host.hostId)
        guard generation == activationGeneration, isPaired else { return }
        if bridge?.sessionList?.displayState == .failed,
           let error = bridge?.sessionList?.error {
            let code = AppStateBridge.appErrorCode(error.code)
            if code == .revoked {
                enterRevoked()
            } else if code == .protocolVersionIncompatible {
                rootState = .upgradeRequired(code)
            } else {
                rootState = .failed(code)
            }
            return
        }

        let sessions = bridge?.sessionRows ?? []
        if case let .openSession(targetHostId, targetSessionId, _) = pendingDeepLink {
            pendingDeepLink = nil
            if targetHostId == host.hostId {
                didBootstrap = true
                let targetTitle = sessions.first(where: {
                    $0.sessionId == targetSessionId
                })?.title ?? ""
                openConversation(
                    hostId: host.hostId,
                    sessionId: targetSessionId,
                    title: targetTitle
                )
                return
            }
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
        // Smart cold-start restore (Policy A): resume the last conversation
        // directly only when it is still actively running or waiting for user
        // confirmation; otherwise land cleanly on the Main Workbench.
        if let restored = bridge?.shell?.lastSession,
           restored.hostId == host.hostId,
           let session = sessions.first(where: { $0.sessionId == restored.sessionId }),
           session.status == .running || session.status == .needsConfirmation {
            openConversation(hostId: host.hostId, session: session)
            return
        }
        rootState = .ready
    }

    /// Deep-link / push-notification entry point. Routes directly to the target
    /// host and session, overriding the default cold-start landing.
    func handleDeepLink(_ target: DeepLinkTarget) {
        pendingDeepLink = target
        guard isPaired else { return }
        switch target {
        case let .openSession(hostId, sessionId, _):
            Task { [weak self] in
                guard let self else { return }
                if self.selectedHostId != hostId {
                    await self.selectHostInSwitcher(hostId)
                } else if self.bridge?.sessionRows.isEmpty != false {
                    await self.bridge?.loadSessions(hostId: hostId)
                }
                // Only the current target may open; a newer link or bootstrap
                // that already consumed this one wins.
                guard self.pendingDeepLink == target,
                      (self.bridge?.hosts ?? []).contains(where: { $0.hostId == hostId })
                else { return }
                let title = self.bridge?.sessionRows.first(where: {
                    $0.hostId == hostId && $0.sessionId == sessionId
                })?.title ?? ""
                self.pendingDeepLink = nil
                self.openConversation(hostId: hostId, sessionId: sessionId, title: title)
            }
        }
    }

    func retryLaunch() async {
        didBootstrap = false
        await bootstrapConversation()
    }

    @discardableResult
    func retryConfiguration() async -> Bool {
        guard !environment.usesFixtures, !isSwitchingInstance else {
            return environment.configuration != nil
        }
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
        let generation = activationGeneration
        bridge = newBridge
        bootstrapError = nextBootstrapError
        activeInstance = active
        dataDirectory = rootDir
        reasoningVisible = config.reasoningVisible
        defaultRunningDelivery = config.defaultRunningDelivery
        conversation = nil
        didBootstrap = false
        isPaired = newBridge?.shell?.auth == .paired
        isRevoked = false
        prefersInvitationAfterDeviceReset = false
        selectedHostId = newBridge?.shell?.lastSession?.hostId
            ?? newBridge?.shell?.defaultHost
        newBridge?.selectedHostId = selectedHostId
        pairing = PairingModel(bridge: newBridge)
        diagnostics = DiagnosticsModel(
            bridge: newBridge,
            appVersion: environment.appVersion,
            stagingDirectory: AppStorageLocations.diagnosticsStagingDirectory(
                in: rootDir,
                instanceId: active.id
            )
        )
        settings = SettingsModel(
            bridge: newBridge,
            appVersion: environment.appVersion,
            dataDirectory: rootDir,
            isStaging: options.staging || active.environment == .staging,
            isFixtureBacked: false,
            onDeviceReset: {},
            appLog: appLog
        )
        accountSettings = newBridge != nil ? AccountSettingsModel(bridge: newBridge) : nil
        cloudSignIn = makeCloudSignIn(bridge: newBridge, instance: active)
        installCallbacks()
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
        bridge?.dataDirectory = AppStorageLocations.shellInstanceDirectory(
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
        selectedHostId = hostId
        bridge?.selectHost(hostId)
        isOfflineCached = (bridge?.sessionList?.showingCached ?? false) && bridge?.sessionHostId == hostId
        dismissSheet()
        rootState = .ready
        // A runtime replaced while backgrounded performs launch restore, but
        // the watch must stay stopped until the ordered foreground resume; the
        // resume opens the selected conversation by identity.
        if !alreadyOpen && !scene.defersObservationStart {
            bridge?.startOpeningConversation(
                hostId: hostId,
                sessionId: sessionId,
                title: title
            )
        }
    }

    func closeConversation() {
        conversation = nil
        bridge?.closeConversation()
    }

    func refreshSwitcher() async {
        await bridge?.loadHosts()
        guard let hostId = selectedHostId ?? bridge?.hosts.first?.hostId else { return }
        selectedHostId = hostId
        bridge?.selectHost(hostId)
        await bridge?.loadSessions(hostId: hostId)
        isOfflineCached = (bridge?.sessionList?.showingCached ?? false) && bridge?.sessionHostId == conversation?.hostId
    }

    func selectHostInSwitcher(_ hostId: String) async {
        guard isPaired, (bridge?.hosts ?? []).contains(where: { $0.hostId == hostId }) else { return }
        selectedHostId = hostId
        bridge?.selectHost(hostId)
        await bridge?.loadSessions(hostId: hostId)
    }

    func selectSessionInSwitcher(_ session: SessionSummary) {
        guard let hostId = selectedHostId ?? bridge?.sessionHostId, !hostId.isEmpty else { return }
        openConversation(hostId: hostId, session: session)
    }

    func finishPairing(hostId: String) {
        bridge?.closeConversation()
        conversation = nil
        isPaired = true
        isRevoked = false
        prefersInvitationAfterDeviceReset = false
        selectedHostId = hostId
        didBootstrap = false
        dismissSheet()
        Task { await bootstrapConversation() }
    }

    func deviceDidReset() {
        bridge?.closeConversation()
        bridge?.stopHostMonitor()
        conversation = nil
        pendingDeepLink = nil
        bridge?.selectedHostId = nil
        SessionCreateMemory.clearAll()
        isPaired = false
        isRevoked = false
        // A reset can only route into invitation pairing from Standalone. A
        // Cloud instance returns to the account welcome/directory root.
        prefersInvitationAfterDeviceReset = activeInstance?.isStandalone == true
        didBootstrap = false
        rootState = .restoring
        dismissSheet()
    }

    func cloudDidSignOut() {
        bridge?.closeConversation()
        bridge?.stopHostMonitor()
        conversation = nil
        pendingDeepLink = nil
        bridge?.selectedHostId = nil
        SessionCreateMemory.clearAll()
        isPaired = false
        isRevoked = false
        prefersInvitationAfterDeviceReset = false
        didBootstrap = false
        rootState = .restoring
        dismissSheet()
    }

    func enterRevoked() {
        bridge?.closeConversation()
        bridge?.stopHostMonitor()
        conversation = nil
        isRevoked = true
        dismissSheet()
    }

    func beginRepairAfterRevocation() {
        guard activeInstance?.isStandalone == true else { return }
        isRevoked = false
        isPaired = false
        prefersInvitationAfterDeviceReset = true
        dismissSheet()
    }

    func forgetAfterRevocation() async {
        try? await bridge?.forgetDevice()
        deviceDidReset()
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
        return nil
    }

    func signOutCloud() async {
        await cloudSignIn?.signOut()
    }

    /// Invitation pairing exists only in Standalone mode. Cloud computers are
    /// authorized by signing in with the same account on the desktop Hub.
    func openManualPairing() {
        guard activeInstance?.isStandalone == true else {
            appLog.log(.notice, .pairing, "pairing.manualPairingIgnored")
            return
        }
        router.present(.invitation)
    }

    /// Switch to the Standalone instance when needed, then open invitation
    /// pairing. The Cloud welcome page's secondary action uses this so the
    /// invitation sheet is never presented while a Cloud instance is active.
    @discardableResult
    func openStandalonePairing() async -> Bool {
        guard await ensureStandaloneForPairing() else { return false }
        presentInvitationIfNeeded()
        return true
    }

    /// Confirm the prompt raised for a Standalone invitation link that arrived
    /// in Cloud mode. The URL is consumed synchronously so the alert dismissal
    /// cannot race the switch; pairing is presented only after the switch
    /// succeeds.
    @discardableResult
    func confirmStandalonePairingLink() -> Task<Void, Never>? {
        guard let url = pendingStandalonePairingURL else { return nil }
        pendingStandalonePairingURL = nil
        isStandalonePairingPromptVisible = false
        return Task { [weak self] in
            guard let self else { return }
            guard await self.ensureStandaloneForPairing() else { return }
            self.presentInvitationIfNeeded()
            await self.pairing.handleOpenURL(url)
        }
    }

    private func ensureStandaloneForPairing() async -> Bool {
        standaloneSwitchError = nil
        if activeInstance?.isStandalone == true {
            return true
        }
        guard let standalone = standaloneServiceOption() else {
            standaloneSwitchError = .configuration
            appLog.log(.error, .pairing, "pairing.standaloneSwitchFailed")
            return false
        }
        if let error = await switchToService(standalone) {
            standaloneSwitchError = error
            appLog.log(.error, .pairing, "pairing.standaloneSwitchFailed")
            return false
        }
        guard activeInstance?.isStandalone == true else {
            standaloneSwitchError = .configuration
            appLog.log(.error, .pairing, "pairing.standaloneSwitchFailed")
            return false
        }
        return true
    }

    /// Dismiss the Cloud-mode switch prompt and discard the pending link.
    func cancelStandalonePairingLink() {
        setStandalonePairingPromptVisible(false)
    }

    /// Single setter for the switch prompt so any dismissal path, including a
    /// system dismissal that never runs Cancel, discards the stored link.
    func setStandalonePairingPromptVisible(_ visible: Bool) {
        isStandalonePairingPromptVisible = visible
        if !visible {
            pendingStandalonePairingURL = nil
        }
    }

    private func standaloneServiceOption() -> AppServiceOption? {
        serviceSelectionContext.options.first { $0.service == .standalone }
    }

    /// An unpaired Standalone instance renders `InvitationView` inline once the
    /// launch restore completes, so presenting the route as well would stack a
    /// second invitation surface. Before the restore finishes the root is still
    /// a spinner, so a link delivered during startup must still present the
    /// sheet or it would be dropped silently.
    private var showsInlineInvitation: Bool {
        didFinishLaunchRestore && !isPaired && cloudSignIn == nil
    }

    private func presentInvitationIfNeeded() {
        guard !showsInlineInvitation else { return }
        router.present(.invitation)
    }

    func dismissInvitationSheet() {
        if pairing.isBusy || pairing.prompt != nil {
            Task { await pairing.cancel() }
        }
        router.dismiss()
    }

    func dismissSheet() {
        router.dismiss()
    }

    @discardableResult
    func scenePhaseDidChange(_ phase: AppScenePhase) -> Task<Void, Never> {
        scenePhase = phase
        guard let transition = scene.accept(phase) else {
            // A duplicate notification must not run any side effect twice.
            // Re-apply the current presentation only; a pending resume keeps
            // the shield up.
            reapplyCurrentScenePresentation()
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
        applyScenePresentation(for: transition)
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

    /// Applies the immediate, non-async part of one accepted phase. The shield
    /// is set here so a sensitive surface is covered before any actual work
    /// starts and before the system takes its app-switcher snapshot.
    private func applyScenePresentation(for transition: AppSceneLifecycle.Transition) {
        switch transition.phase {
        case .inactive:
            isPrivacyShieldVisible = true
        case .background:
            isPrivacyShieldVisible = true
        case .active:
            if isRevoked {
                // The revoked screen carries no conversation content.
                isPrivacyShieldVisible = false
            } else if transition.resumesObservation {
                // Keep the last authorized frame covered until the ordered
                // resume has reconciled it from Core's retained cursor.
                isPrivacyShieldVisible = true
            } else {
                isPrivacyShieldVisible = false
            }
        }
    }

    /// Idempotent presentation for a repeated notification for the current
    /// phase. Unlike a real transition it never starts or completes a resume,
    /// and it never reveals content while a background resume is pending.
    private func reapplyCurrentScenePresentation() {
        switch scene.phase {
        case .inactive, .background:
            isPrivacyShieldVisible = true
        case .active:
            if isRevoked {
                isPrivacyShieldVisible = false
            } else if scene.observationSuspended {
                isPrivacyShieldVisible = true
            } else {
                isPrivacyShieldVisible = false
            }
        }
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
                await resumeObservationAfterBackground(transition)
            }
        }
    }

    /// One ordered foreground resume for the currently selected, authorized
    /// session. The shield stays up until the watch has reconnected from Core's
    /// retained cursor; every step after an await is fenced against a newer
    /// transition and a replaced runtime.
    private func resumeObservationAfterBackground(_ transition: AppSceneLifecycle.Transition) async {
        guard scene.isCurrent(transition) else { return }
        let activation = activationGeneration
        if isRevoked {
            // The revoked screen carries no conversation content and needs no
            // watch or host probe.
            revealAfterSceneTransition(transition)
            return
        }
        guard isPaired else {
            revealAfterSceneTransition(transition)
            return
        }
        if let bridge {
            let hostIds = bridge.hosts.map(\.hostId)
            if !hostIds.isEmpty {
                bridge.startHostMonitor(hostIds: hostIds)
            }
            if let active = conversation,
               bridge.openHostId == active.hostId,
               bridge.openSessionId == active.sessionId,
               bridge.conversation?.status != .failed {
                await bridge.reconnectConversation()
            } else if let active = conversation, bridge.host(active.hostId) != nil {
                await bridge.openConversation(
                    hostId: active.hostId,
                    sessionId: active.sessionId,
                    title: active.title
                )
            } else if let hostId = selectedHostId ?? bridge.hosts.first?.hostId {
                await bridge.loadSessions(hostId: hostId)
            }
        }
        guard scene.isCurrent(transition), activationGeneration == activation else { return }
        revealAfterSceneTransition(transition)
    }

    /// Ends one background suspension and reveals the current content, but only
    /// while this transition is still the newest. A newer background or
    /// inactive notification keeps the shield up.
    private func revealAfterSceneTransition(_ transition: AppSceneLifecycle.Transition) {
        guard scene.isCurrent(transition) else { return }
        scene.observationDidResume()
        isPrivacyShieldVisible = false
    }

    /// A replacement has already run launch restore against its new bridge,
    /// which is the resume for that generation. Resolve a foreground resume
    /// queued for the old runtime so the privacy shield cannot stay up until
    /// another background-to-active cycle. A newer replacement owns its own
    /// reconciliation.
    private func reconcileSceneAfterRuntimeReplacement(generation: UInt64) {
        guard activationGeneration == generation,
              scene.reconcileAfterRuntimeReplacement()
        else { return }
        isPrivacyShieldVisible = false
    }

    func handleScenePhase(_ phase: AppScenePhase) async {
        await scenePhaseDidChange(phase).value
    }

    /// Observe iOS network path transitions (e.g. Wi-Fi <-> Cellular or offline
    /// recovery) so foreground WebSocket connections do not wait for keepalive
    /// timeout. The scene lifecycle owns suspension and resume, so only an
    /// active, resumed, paired and unrevoked shell may reconnect: a background
    /// or revoked/unpaired scene has no live watch to speed up, and reacting to
    /// a path change there would undo the ordered pause/resume contract.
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

    func handleNetworkPathChange(isSatisfied: Bool, interfaceSignature: String) async {
        let nextSignature = isSatisfied ? interfaceSignature : "unsatisfied"
        defer { lastNetworkPathSignature = nextSignature }
        guard let previous = lastNetworkPathSignature,
              previous != nextSignature,
              isSatisfied,
              scene.isActiveAndResumed,
              !isRevoked,
              isPaired,
              let bridge else {
            return
        }
        let hostIds = bridge.hosts.map(\.hostId)
        if !hostIds.isEmpty {
            bridge.startHostMonitor(hostIds: hostIds)
        }
        if conversation != nil {
            await bridge.reconnectConversation()
        }
    }

    func handleOpenURL(_ url: URL) async {
        if CloudSignInModel.isCloudCallback(url) {
            await cloudSignIn?.receiveCallback(url)
            return
        }
        guard InvitationParser.isPairingRoute(url) else {
            appLog.log(.notice, .pairing, "pairing.nonPairingLinkIgnored")
            return
        }
        guard activeInstance?.isStandalone == true else {
            pendingStandalonePairingURL = url
            isStandalonePairingPromptVisible = true
            return
        }
        presentInvitationIfNeeded()
        await pairing.handleOpenURL(url)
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
        do {
            _ = try config.removeCloudCA(instanceID: "cloud-local")
            if activeInstance?.id == "cloud-local" {
                return await switchInstance(id: "cloud-local")
            }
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

    func switchInstance(id: String) async -> AppErrorCode? {
        guard !isSwitchingInstance,
              let config = environment.configuration,
              let target = config.instances.first(where: { $0.id == id }) else {
            return .unavailable
        }
        isSwitchingInstance = true
        defer { isSwitchingInstance = false }
        do {
            let newBridge = try await environment.makeBridge(for: target)
            _ = try config.activate(id: id)
            bridge?.closeConversation()
            bridge?.stopHostMonitor()
            activationGeneration &+= 1
            let generation = activationGeneration
            bridge = newBridge
            bootstrapError = nil
            activeInstance = target
            dataDirectory = target.dataDirectory
            conversation = nil
            didBootstrap = false
            isPaired = newBridge.shell?.auth == .paired
            isRevoked = false
            prefersInvitationAfterDeviceReset = false
            selectedHostId = newBridge.shell?.lastSession?.hostId
                ?? newBridge.shell?.defaultHost
            defaultRunningDelivery = config.defaultRunningDelivery
            newBridge.selectedHostId = selectedHostId
            pairing = PairingModel(bridge: newBridge)
            diagnostics = DiagnosticsModel(
                bridge: newBridge,
                appVersion: environment.appVersion,
                stagingDirectory: AppStorageLocations.diagnosticsStagingDirectory(
                    in: environment.dataDirectory,
                    instanceId: target.id
                )
            )
            settings = SettingsModel(
                bridge: newBridge,
                appVersion: environment.appVersion,
                dataDirectory: target.dataDirectory,
                isStaging: options.staging || target.environment == .staging,
                isFixtureBacked: environment.usesFixtures,
                onDeviceReset: {},
                appLog: appLog
            )
            accountSettings = AccountSettingsModel(bridge: newBridge)
            cloudSignIn = makeCloudSignIn(bridge: newBridge, instance: target)
            installCallbacks()
            await launchRestore()
            reconcileSceneAfterRuntimeReplacement(generation: generation)
            return nil
        } catch {
            return error.appErrorCode
        }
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
        let generation = activationGeneration
        bridge = newBridge
        conversation = nil
        didBootstrap = false
        isPaired = newBridge.shell?.auth == .paired
        isRevoked = false
        selectedHostId = newBridge.shell?.lastSession?.hostId
            ?? newBridge.shell?.defaultHost
        newBridge.selectedHostId = selectedHostId
        pairing = PairingModel(bridge: newBridge)
        diagnostics = DiagnosticsModel(
            bridge: newBridge,
            appVersion: environment.appVersion,
            stagingDirectory: AppStorageLocations.diagnosticsStagingDirectory(
                in: environment.dataDirectory,
                instanceId: activeInstance?.id
            )
        )
        accountSettings = AccountSettingsModel(bridge: newBridge)
        installCallbacks()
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
