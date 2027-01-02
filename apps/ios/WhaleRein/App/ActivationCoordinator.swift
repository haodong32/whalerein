// Identity lifecycle (pairing completion, revocation, reset, Cloud sign-out,
// projection reconciliation) and activation replacement (instance switching,
// local CA changes, model rebuilds, fixture scenarios) for ``AppRuntime``.

import Foundation
import WhaleReinMobile

@MainActor
final class ActivationCoordinator {
    unowned let runtime: AppRuntime

    init(runtime: AppRuntime) {
        self.runtime = runtime
    }

    // MARK: - Identity & projection lifecycle

    func finishPairing(hostId: String) {
        guard !runtime.isRevoked else { return }
        runtime.bridge?.closeConversation()
        runtime.conversation = nil
        runtime.bootstrapEpoch &+= 1
        runtime.bootstrappingGeneration = nil
        runtime.bootstrappingEpoch = nil
        runtime.refreshPairedState(overriding: true)
        runtime.prefersInvitationAfterDeviceReset = false
        runtime.applySelectedHost(hostId)
        runtime.didBootstrap = false
        runtime.dismissSheet()
        Task { [runtime] in await runtime.bootstrapConversation() }
    }

    private func endIdentitySession(
        rootState: RootState,
        prefersInvitation: Bool?,
        forcing: Bool
    ) {
        clearIdentityScopedFiles()
        runtime.cleanupIdentityScopedNotifications()
        let alreadyEndedForRevocation = runtime.revokedOverride == true
            || runtime.rootState == .revoked
        guard forcing || !alreadyEndedForRevocation else { return }
        runtime.lifecycleEpoch &+= 1
        runtime.notice = nil
        runtime.bridge?.closeConversation()
        runtime.bridge?.stopHostMonitor()
        runtime.conversation = nil
        runtime.deferredForegroundOpen = nil
        runtime.pendingDeepLink = nil
        runtime.discardStandalonePairingSession()
        runtime.applySelectedHost(nil)
        runtime.isOfflineCached = false
        runtime.refreshPairedState(overriding: false)
        runtime.revocationForgetError = nil
        if let prefersInvitation {
            runtime.prefersInvitationAfterDeviceReset = prefersInvitation
        }
        runtime.revokedOverride = rootState == .revoked ? true : false
        runtime.rootState = rootState
        runtime.didBootstrap = false
        runtime.bootstrapEpoch &+= 1
        runtime.bootstrappingGeneration = nil
        runtime.bootstrappingEpoch = nil
        runtime.dismissOwnedSheets()
        runtime.dismissSheet()
    }

    func deviceDidReset() {
        endIdentitySession(
            rootState: .restoring,
            prefersInvitation: runtime.activeInstance?.isStandalone == true,
            forcing: true
        )
    }

    func cloudDidSignOut() {
        endIdentitySession(rootState: .restoring, prefersInvitation: false, forcing: false)
    }

    func enterRevoked() {
        endIdentitySession(rootState: .revoked, prefersInvitation: nil, forcing: false)
    }

    func applyCoreAccess(_ access: AccessState) {
        switch access {
        case .revoked:
            runtime.enterRevoked()
        case .upgradeRequired(let error):
            runtime.rootState = .upgradeRequired(error.code)
        case .none:
            break
        }
    }

    func applyUnobservedAccessFailure(_ code: ErrorCode) {
        switch code {
        case .revoked:
            runtime.enterRevoked()
        case .protocolIncompatible:
            runtime.rootState = .upgradeRequired(code)
        default:
            break
        }
    }

    private var canReconcileShellChange: Bool {
        runtime.didFinishLaunchRestore
            && !runtime.isRevoked
            && !runtime.isAccessBlocked
            && !runtime.isSwitchingInstance
    }

    func projectionDidChange() {
        guard let bridge = runtime.bridge else { return }
        runtime.notificationsDidChange()
        reconcileLandingProjection()
        reconcilePairingProjection()
        if let cloud = runtime.cloudSignIn, !runtime.isRevoked {
            if cloud.phase == .signedOut,
               runtime.didFinishLaunchRestore,
               bridge.shellCloudAccount != nil {
                let generation = runtime.activationGeneration
                Task { @MainActor [runtime] in
                    guard runtime.activationGeneration == generation else { return }
                    await cloud.applyShellRestore(allowAutoRoute: false)
                }
            } else {
                cloud.applyShellDirectory()
            }
        }
        guard runtime.didFinishLaunchRestore, !runtime.isRevoked, !runtime.isAccessBlocked else { return }
        runtime.resolvePendingDeepLink()
        guard runtime.conversation == nil else { return }
        switch runtime.rootState {
        case .empty(.noHosts) where !bridge.hosts.isEmpty,
             .empty(.noSessions) where !bridge.sessionRows.isEmpty:
            runtime.rootState = .ready
        default:
            break
        }
    }

    private func reconcileLandingProjection() {
        guard let bridge = runtime.bridge else { return }
        if let override = runtime.pairedProjectionOverride,
           let projected = bridge.shell?.landing.isPairedLanding,
           projected == override {
            runtime.pairedProjectionOverride = nil
        }
        if let override = runtime.revokedOverride,
           let projected = bridge.shell?.landing.isRevokedLanding,
           projected == override {
            runtime.revokedOverride = nil
        }
        if let selected = runtime.selectedHostId,
           !bridge.hosts.contains(where: { $0.hostId == selected }) {
            runtime.applySelectedHost(
                bridge.shell?.landing.pairedActiveHostId
                    ?? bridge.hosts.first?.hostId
            )
        }
    }

    func reconcilePairingProjection() {
        guard let pairingBridge = runtime.standaloneFlowSession?.bridge ?? runtime.bridge else { return }
        guard let outcome = pairingBridge.shell?.pairing.outcome else {
            runtime.handledPairingOutcomeSignature = nil
            // Core publishes the confirmed prompt without a terminal outcome.
            // Let the flow observe that projection change so a still-presented
            // manual-link drawer clears when the fingerprint page appears.
            _ = runtime.standaloneFlowSession?.model.applyPairingProjection()
            return
        }
        if let session = runtime.standaloneFlowSession,
           let event = session.model.applyPairingProjection() {
            switch event {
            case let .completed(hostId):
                runtime.handledPairingOutcomeSignature = nil
                runtime.completedStandalonePairing(hostId: hostId)
                return
            case .failed:
                break
            }
        }
        applyPairingAccessFailure(outcome)
    }

    private func applyPairingAccessFailure(_ outcome: AppPairingOutcome) {
        let signature = "\(outcome.code ?? ""):\(outcome.failure.map { String(describing: $0) } ?? "")"
        guard signature != runtime.handledPairingOutcomeSignature else { return }
        runtime.handledPairingOutcomeSignature = signature
        switch outcome.failure {
        case .revoked:
            applyUnobservedAccessFailure(.revoked)
        case .protocolVersionIncompatible:
            applyUnobservedAccessFailure(.protocolIncompatible)
        default:
            break
        }
    }

    func shellAuthDidChange(_ auth: AuthState) {
        guard canReconcileShellChange, !runtime.settings.isBusy else { return }
        if let cloud = runtime.cloudSignIn {
            guard !cloud.isSigningOut else { return }
            switch auth {
            case .signedOut:
                guard runtime.isPaired || cloud.phase.isSignedIn else { return }
                cloud.markSignedOutLocally(
                    pending: runtime.bridge?.shell?.cloud.logoutPending ?? false
                )
                cloudDidSignOut()
            case .signedIn:
                guard runtime.isPaired else { return }
                cloudDidSignOut()
                Task { @MainActor [runtime] in
                    await runtime.cloudSignIn?.directory.refreshDirectory()
                }
            case .paired, .unknown:
                break
            @unknown default:
                break
            }
            return
        }
        if runtime.isPaired, auth == .signedOut, runtime.activeInstance?.isStandalone == true {
            deviceDidReset()
        }
    }

    func beginRepairAfterRevocation() {
        guard runtime.activeInstance?.isStandalone == true else { return }
        runtime.rootState = .restoring
        runtime.revokedOverride = false
        runtime.refreshPairedState(overriding: false)
        runtime.revocationForgetError = nil
        runtime.prefersInvitationAfterDeviceReset = true
        runtime.dismissSheet()
    }

    func forgetAfterRevocation() async {
        runtime.revocationForgetError = nil
        let generation = runtime.activationGeneration
        guard let bridge = runtime.bridge else {
            deviceDidReset()
            return
        }
        let isStandalone = runtime.activeInstance?.isStandalone == true
        do {
            if isStandalone {
                try await bridge.forgetDevice()
            } else {
                try await bridge.forgetLocalDevice()
            }
            guard generation == runtime.activationGeneration else { return }
            runtime.revocationForgetError = nil
            deviceDidReset()
            if !isStandalone {
                await runtime.cloudSignIn?.resumeAfterDeviceReset()
            }
        } catch {
            guard generation == runtime.activationGeneration else { return }
            runtime.revocationForgetError = error.coreErrorCode
        }
    }

    func signOutCloud() async {
        await runtime.cloudSignIn?.signOut()
    }

    // MARK: - Instance switching, CA & cache cleanup

    func enableLocal(pem: String) async -> BootstrapError? {
        guard let config = runtime.environment.configuration else { return .configuration }
        do {
            _ = try config.enableLocal(pem: pem)
            return await switchInstance(id: "cloud-local")
        } catch {
            return (error as? BootstrapError) ?? .configuration
        }
    }

    func removeLocalCA() async -> BootstrapError? {
        guard let config = runtime.environment.configuration else { return .configuration }
        if runtime.activeInstance?.id == "cloud-local" {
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
            return (error as? BootstrapError) ?? .configuration
        }
    }

    func switchToService(_ option: AppServiceOption) async -> BootstrapError? {
        guard let config = runtime.environment.configuration else { return .configuration }
        if option.kind == .createStaging || option.kind == .createLocal {
            let environment: AppCloudEnvironment = option.kind == .createLocal ? .local : .staging
            do {
                _ = try config.save(
                    AppInstanceInput(
                        id: option.id,
                        service: .cloud,
                        environment: environment,
                        dataDirectory: "instances/\(option.id)/data",
                        standaloneCAPEM: nil
                    )
                )
            } catch {
                return (error as? BootstrapError) ?? .configuration
            }
        }
        return await switchInstance(id: option.id)
    }

    func clearIdentityScopedFiles() {
        if let shellInstanceDirectory = runtime.bridge?.shellInstanceDirectory {
            let downloads = shellInstanceDirectory.appendingPathComponent(
                AppStorageLocations.attachmentsDirectoryName,
                isDirectory: true
            )
            try? FileManager.default.removeItem(at: downloads)
            // Core's persistent attachment cache lives in purgeable Caches, so
            // a signed-out identity must sweep it too instead of relying only on
            // Core's in-band reset. The instance id is the last path component
            // of the shell's per-instance directory.
            let instanceId = shellInstanceDirectory.lastPathComponent
            let cache = AppStorageLocations.attachmentCacheDirectory(
                instanceId: instanceId
            )
            try? FileManager.default.removeItem(at: cache)
            // Keep the empty protected directory present so signing back in on
            // the same live bridge never fails Core's `validate_destination`.
            _ = try? AppStorageLocations.prepareAttachmentCacheDirectory(
                instanceId: instanceId
            )
            // Staged composer uploads are private user content scoped to this
            // instance. Forgetting/revoking/signing out clears only this
            // instance's staging directory without touching sibling instances.
            LocalUploadStaging.forShellInstanceDirectory(shellInstanceDirectory).purgeAll()
        }
        ImagePipeline.shared.purge()
        StreamMarkdownEngine.purgeAll()
        SwiftMathRenderer.shared.purgeAll()
    }

    func clearUnownedIdentityFilesIfNeeded() {
        guard let shell = runtime.bridge?.shell else { return }
        let ownsIdentity: Bool
        if shell.serviceKind == .cloud {
            ownsIdentity = shell.auth != .signedOut || shell.cloud.account != nil
        } else {
            ownsIdentity = shell.auth != .signedOut
        }
        guard !ownsIdentity else { return }
        clearIdentityScopedFiles()
    }

    func clearActivationScopedPresentation(preservingStandaloneFlow: Bool = false) {
        runtime.notice = nil
        runtime.presentation.dismissOwnedSheets(preservingStandalonePairing: preservingStandaloneFlow)
        if !preservingStandaloneFlow {
            runtime.standalonePairingRootError = nil
        }
        runtime.standaloneSwitchError = nil
        runtime.pendingDeepLink = nil
    }

    func switchInstance(
        id: String,
        preservingStandaloneFlow: Bool = false
    ) async -> BootstrapError? {
        guard !runtime.isSwitchingInstance,
              let config = runtime.environment.configuration,
              config.instances.contains(where: { $0.id == id }) else {
            return .bridgeUnavailable(.unavailable)
        }
        runtime.isSwitchingInstance = true
        defer { runtime.isSwitchingInstance = false }
        let lifecycle = runtime.lifecycleEpoch
        let target: AppInstance
        do {
            target = try config.prepare(instanceID: id)
        } catch {
            return (error as? BootstrapError) ?? .configuration
        }
        let newBridge: AppStateBridge
        do {
            newBridge = try await runtime.environment.makeBridge(for: target)
        } catch {
            return (error as? BootstrapError) ?? .bridgeUnavailable(.internal)
        }
        guard lifecycle == runtime.lifecycleEpoch else { return .bridgeUnavailable(.cancelled) }
        do {
            _ = try config.activate(id: id)
        } catch {
            return (error as? BootstrapError) ?? .configuration
        }
        if !preservingStandaloneFlow {
            runtime.discardStandalonePairingSession()
        }
        runtime.cleanupIdentityScopedNotifications()
        runtime.bridge?.closeConversation()
        runtime.bridge?.stopHostMonitor()
        runtime.activationGeneration &+= 1
        runtime.lifecycleEpoch &+= 1
        let generation = runtime.activationGeneration
        clearActivationScopedPresentation(preservingStandaloneFlow: preservingStandaloneFlow)
        ImagePipeline.shared.purge()
        StreamMarkdownEngine.purgeAll()
        SwiftMathRenderer.shared.purgeAll()
        runtime.bridge = newBridge
        runtime.bootstrapError = nil
        runtime.activeInstance = target
        runtime.reconfigureNotificationIdentity()
        runtime.dataDirectory = runtime.environment.dataDirectory
        runtime.didFinishLaunchRestore = false
        runtime.rootState = .restoring
        runtime.conversation = nil
        runtime.didBootstrap = false
        runtime.refreshPairedState()
        runtime.revokedOverride = nil
        runtime.prefersInvitationAfterDeviceReset = false
        runtime.applySelectedHost(
            newBridge.shell?.landing.pairedActiveHostId
                ?? newBridge.shell?.lastSession?.hostId
                ?? newBridge.shell?.defaultHost
        )
        runtime.defaultRunningDelivery = config.defaultRunningDelivery
        runtime.forwardDefaultRunningDelivery()
        rebuildActivationModels(for: target, bridge: newBridge)
        await runtime.launchRestore()
        if generation == runtime.activationGeneration {
            await runtime.notificationsDidFinishLaunchRestore()
        }
        runtime.systemLifecycle.reconcileSceneAfterRuntimeReplacement(generation: generation)
        return nil
    }

    func rebuildActivationModels(for instance: AppInstance?, bridge: AppStateBridge?) {
        let models = AppRuntime.makeActivationModels(
            instance: instance,
            bridge: bridge,
            environment: runtime.environment,
            options: runtime.options,
            appLog: runtime.appLog
        )
        runtime.diagnostics = models.diagnostics
        runtime.settings = models.settings
        runtime.standaloneHosts = models.standaloneHosts
        runtime.accountSettings = models.accountSettings
        runtime.cloudSignIn = runtime.makeCloudSignIn(bridge: bridge, instance: instance)
        runtime.installCallbacks()
    }

    #if DEBUG
    @discardableResult
    func apply(_ scenario: Scenario) async -> Bool {
        guard let newBridge = AppComposition.makeScenarioBridge(for: scenario) else {
            runtime.scenarioTransitionFailed = true
            return false
        }
        runtime.cleanupIdentityScopedNotifications()
        runtime.bridge?.closeConversation()
        runtime.bridge?.stopHostMonitor()
        runtime.activationGeneration &+= 1
        runtime.lifecycleEpoch &+= 1
        let generation = runtime.activationGeneration
        clearActivationScopedPresentation()
        runtime.bridge = newBridge
        runtime.reconfigureNotificationIdentity()
        runtime.conversation = nil
        runtime.didBootstrap = false
        runtime.didFinishLaunchRestore = false
        runtime.rootState = .restoring
        runtime.refreshPairedState()
        runtime.revokedOverride = nil
        runtime.applySelectedHost(
            newBridge.shell?.landing.pairedActiveHostId
                ?? newBridge.shell?.lastSession?.hostId
                ?? newBridge.shell?.defaultHost
        )
        runtime.forwardDefaultRunningDelivery()
        rebuildActivationModels(for: runtime.activeInstance, bridge: newBridge)
        await runtime.start()
        runtime.systemLifecycle.reconcileSceneAfterRuntimeReplacement(generation: generation)
        return true
    }

    func exitFixture(openDeveloperTools: Bool = false) async {
        guard let exitFixtureHandler = runtime.exitFixtureHandler else {
            runtime.scenarioTransitionFailed = true
            return
        }
        await exitFixtureHandler(openDeveloperTools)
    }
    #endif
}

@MainActor
extension AppRuntime {
    func finishPairing(hostId: String) {
        activation.finishPairing(hostId: hostId)
    }

    func deviceDidReset() {
        activation.deviceDidReset()
    }

    func cloudDidSignOut() {
        activation.cloudDidSignOut()
    }

    func enterRevoked() {
        activation.enterRevoked()
    }

    func applyCoreAccess(_ access: AccessState) {
        activation.applyCoreAccess(access)
    }

    func applyUnobservedAccessFailure(_ code: ErrorCode) {
        activation.applyUnobservedAccessFailure(code)
    }

    func projectionDidChange() {
        activation.projectionDidChange()
    }

    func reconcilePairingProjection() {
        activation.reconcilePairingProjection()
    }

    func shellAuthDidChange(_ auth: AuthState) {
        activation.shellAuthDidChange(auth)
    }

    func beginRepairAfterRevocation() {
        activation.beginRepairAfterRevocation()
    }

    func forgetAfterRevocation() async {
        await activation.forgetAfterRevocation()
    }

    func signOutCloud() async {
        await activation.signOutCloud()
    }

    func enableLocal(pem: String) async -> BootstrapError? {
        await activation.enableLocal(pem: pem)
    }

    func removeLocalCA() async -> BootstrapError? {
        await activation.removeLocalCA()
    }

    func switchToService(_ option: AppServiceOption) async -> BootstrapError? {
        await activation.switchToService(option)
    }

    func switchInstance(
        id: String,
        preservingStandaloneFlow: Bool = false
    ) async -> BootstrapError? {
        await activation.switchInstance(id: id, preservingStandaloneFlow: preservingStandaloneFlow)
    }

    #if DEBUG
    @discardableResult
    func apply(_ scenario: Scenario) async -> Bool {
        await activation.apply(scenario)
    }

    func exitFixture(openDeveloperTools: Bool = false) async {
        await activation.exitFixture(openDeveloperTools: openDeveloperTools)
    }
    #endif
}
