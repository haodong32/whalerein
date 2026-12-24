// Cloud auth, identity-exit and pairing-outcome projection for the
// runtime. Core's pushed landing/access projections stay the source of
// truth; this coordinator only translates them into the shell-owned root
// lifecycle and Cloud presentation.

import Foundation
import Network
import WhaleReinMobile

/// Owns one orchestration seam for ``AppRuntime``.
///
/// The coordinator is stateless: every field it reads or writes lives on
/// the runtime it receives, so replacing the activation stays a runtime
/// concern and the call graph keeps its activation-generation fences.
@MainActor
final class CloudRuntimeCoordinator {
    unowned let runtime: AppRuntime

    init(runtime: AppRuntime) {
        self.runtime = runtime
    }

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
        runtime.activation.clearIdentityScopedFiles()
        // `isRevoked` also reflects Core's landing projection, which may already
        // report the revocation before this exit runs; the local terminal state
        // is the one that makes a second exit idempotent.
        let alreadyEndedForRevocation = runtime.revokedOverride == true
            || self.runtime.rootState == .revoked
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
        self.runtime.rootState = rootState
        runtime.didBootstrap = false
        runtime.bootstrapEpoch &+= 1
        runtime.bootstrappingGeneration = nil
        runtime.bootstrappingEpoch = nil
        runtime.dismissOwnedSheets()
        runtime.dismissSheet()
    }

    func deviceDidReset() {
        // A reset can only route into the Standalone pairing root from
        // Standalone. A Cloud instance returns to the account welcome/directory
        // root.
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

    /// Project Core's authoritative shell access state into the single root
    /// lifecycle state. `.none` is a no-op: repair and reset flows own recovery.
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

    /// One explicit transition for an access failure Core cannot observe as a
    /// dispatch error: the asynchronous Standalone pairing outcome.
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
        runtime.didFinishLaunchRestore
            && !runtime.isRevoked
            && !runtime.isAccessBlocked
            && !runtime.isSwitchingInstance
    }

    /// Reconcile the live root and the Cloud presentation with Core's latest
    /// pushed snapshot. The cold start no longer polls or re-reads after leaving
    /// the restoring state: the authoritative shell, the Cloud directory and the
    /// session page arrive through this hook.
    func projectionDidChange() {
        guard let bridge = runtime.bridge else { return }
        reconcileLandingProjection()
        runtime.reconcilePairingProjection()
        // The revoked screen's Forget flow owns the Cloud model reset, so a
        // pushed shell projection must not end the presentation underneath it.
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
        // The cached projection can report an empty root before the ordered
        // bootstrap branch lands its rows; upgrade that placeholder in place.
        guard runtime.conversation == nil else { return }
        switch runtime.rootState {
        case .empty(.noHosts) where !bridge.hosts.isEmpty,
             .empty(.noSessions) where !bridge.sessionRows.isEmpty:
            runtime.rootState = .ready
        default:
            break
        }
    }

    /// Reconcile the shell-owned overrides with Core's pushed landing
    /// projection so they cannot drift from Core.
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
        // The transient UI Host selection must stay a valid Host. Core's landing
        // is the fallback when the selected Host disappeared.
        if let selected = runtime.selectedHostId,
           !bridge.hosts.contains(where: { $0.hostId == selected }) {
            runtime.applySelectedHost(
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
        guard let pairingBridge = runtime.standaloneFlowSession?.bridge ?? runtime.bridge else { return }
        guard let outcome = pairingBridge.shell?.pairing.outcome else {
            // A new attempt clears the projection; allow the next failure to be
            // acted on again.
            runtime.handledPairingOutcomeSignature = nil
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

    /// Terminal pairing failures Core cannot observe as a dispatch error map
    /// onto the access lifecycle. The comparison against the signature keeps one
    /// retained projection from re-entering the state on every refresh.
    private func applyPairingAccessFailure(_ outcome: AppPairingOutcome) {
        let signature = "\(outcome.code ?? ""):\(outcome.failure.map { String(describing: $0) } ?? "")"
        guard signature != runtime.handledPairingOutcomeSignature else { return }
        runtime.handledPairingOutcomeSignature = signature
        switch outcome.failure {
        case .revoked:
            runtime.applyUnobservedAccessFailure(.revoked)
        case .protocolVersionIncompatible:
            runtime.applyUnobservedAccessFailure(.protocolIncompatible)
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
                runtime.cloudDidSignOut()
            case .signedIn:
                // The account survives, but this installation no longer has a
                // paired Host (for example another generation removed it).
                guard runtime.isPaired else { return }
                runtime.cloudDidSignOut()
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
            // The Standalone pairing ended remotely; route to invitation.
            runtime.deviceDidReset()
        }
    }

    func beginRepairAfterRevocation() {
        guard runtime.activeInstance?.isStandalone == true else { return }
        // Core keeps ShellSnapshot.access until an authoritative healthy load
        // or a confirmed pairing clears it. Repair therefore resets the local
        // root and relies on the pairing flow to clear Core's retained access
        // state; a revoked pairing outcome re-enters revoked through the
        // runtime's access handler before pairing succeeds.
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
            runtime.deviceDidReset()
            return
        }
        let isStandalone = runtime.activeInstance?.isStandalone == true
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
            guard generation == runtime.activationGeneration else { return }
            runtime.revocationForgetError = nil
            runtime.deviceDidReset()
            if !isStandalone {
                // Core keeps the signed-in Cloud account after a local
                // identity reset. Restore it from that authoritative state so
                // Forget returns to the directory instead of a welcome screen
                // carrying the stale revoked error, and so stale directory
                // rows cannot outlive the pairing they described.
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
}

@MainActor
extension AppRuntime {
    func finishPairing(hostId: String) {
        cloudRuntime.finishPairing(hostId: hostId)
    }

    func deviceDidReset() {
        cloudRuntime.deviceDidReset()
    }

    func cloudDidSignOut() {
        cloudRuntime.cloudDidSignOut()
    }

    func enterRevoked() {
        cloudRuntime.enterRevoked()
    }

    func applyCoreAccess(_ access: AccessState) {
        cloudRuntime.applyCoreAccess(access)
    }

    func applyUnobservedAccessFailure(_ code: ErrorCode) {
        cloudRuntime.applyUnobservedAccessFailure(code)
    }

    func projectionDidChange() {
        cloudRuntime.projectionDidChange()
    }

    func reconcilePairingProjection() {
        cloudRuntime.reconcilePairingProjection()
    }

    func shellAuthDidChange(_ auth: AuthState) {
        cloudRuntime.shellAuthDidChange(auth)
    }

    func beginRepairAfterRevocation() {
        cloudRuntime.beginRepairAfterRevocation()
    }

    func forgetAfterRevocation() async {
        await cloudRuntime.forgetAfterRevocation()
    }

    func signOutCloud() async {
        await cloudRuntime.signOutCloud()
    }
}
