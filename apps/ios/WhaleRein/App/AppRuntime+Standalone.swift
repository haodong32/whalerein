// Temporary Standalone pairing session owned by the runtime.
//
// Entering the pairing flow from the Cloud welcome page must not switch the
// persisted active instance: the shell materializes the Standalone instance
// config without selecting it, opens an in-memory bridge and destroys it again
// on back/cancel. Only a completed Core pairing persists `activate("standalone")`
// and replaces the runtime activation.

import Foundation
import WhaleReinMobile

/// One open pairing container. `isTemporary` is true when the app is on Cloud and
/// the bridge exists only for this flow; it is false when the active instance is
/// already Standalone and the flow reuses the active bridge.
@MainActor
final class StandalonePairingFlowSession {
    let instanceId: String
    let isTemporary: Bool
    /// Where the container is mounted; kept here so an activation replacement
    /// (CA reload) can restore the same root/sheet mode.
    var mode: StandalonePairingPresentation
    /// Lifecycle fence captured when the session opened. A CA-triggered activation
    /// reload bumps the runtime fence, so the reload refreshes this value.
    var epoch: UInt64
    let model: StandalonePairingFlowModel
    private(set) var bridge: AppStateBridge?

    init(
        instanceId: String,
        isTemporary: Bool,
        mode: StandalonePairingPresentation,
        epoch: UInt64,
        bridge: AppStateBridge,
        model: StandalonePairingFlowModel
    ) {
        self.instanceId = instanceId
        self.isTemporary = isTemporary
        self.mode = mode
        self.epoch = epoch
        self.bridge = bridge
        self.model = model
    }

    func replaceBridge(_ bridge: AppStateBridge, hasCA: Bool) {
        self.bridge = bridge
        model.replaceBridge(bridge, hasCA: hasCA)
    }

    /// Cancel a pairing attempt that is still waiting on the owner, then release
    /// the temporary controller. Dropping the reference releases Core's handle.
    func teardown() async {
        await model.cancelConfirmation()
        guard isTemporary, let bridge else { return }
        self.bridge = nil
        model.releaseBridge()
        bridge.closeConversation()
        await bridge.stopHostMonitorAndWait()
    }
}

/// Where the pairing container is mounted. The unpaired Standalone root renders
/// it inline; the Cloud welcome, a paired Standalone and Cloud deep links present
/// it as a sheet. The two modes are mutually exclusive.
enum StandalonePairingPresentation: Equatable, Sendable {
    case root
    case sheet
}

extension AppRuntime {
    var isStandalonePairingFlowOpen: Bool { standaloneFlowSession != nil }

    /// Entry point used by the Cloud welcome secondary action and the paired
    /// "add computer" entries. `initialURL` carries a deep link into the same
    /// container.
    func openStandalonePairingFlow(url: URL? = nil) {
        Task { _ = await beginStandalonePairingFlow(initialURL: url, presentation: .sheet) }
    }

    /// Open (or re-activate) the pairing container. On Cloud this materializes
    /// the Standalone instance config and opens an in-memory bridge without
    /// touching `active_instance`; on Standalone it reuses the active bridge.
    @discardableResult
    func beginStandalonePairingFlow(
        initialURL: URL? = nil,
        presentation mode: StandalonePairingPresentation = .sheet
    ) async -> BootstrapError? {
        guard !isRevoked, !isSwitchingInstance else { return .bridgeUnavailable(.unavailable) }
        if let existing = standaloneFlowSession {
            existing.mode = mode
            presentation.showsStandalonePairing = true
            presentation.standalonePairingIsRoot = mode == .root
            if let initialURL { await existing.model.handleOpenURL(initialURL) }
            return nil
        }
        guard let config = environment.configuration else { return .configuration }

        var instanceId = "standalone"
        var isTemporary = false
        var hasCA = false
        let bridge: AppStateBridge
        if activeInstance?.isStandalone == true, let active = self.bridge {
            instanceId = activeInstance?.id ?? instanceId
            hasCA = activeInstance?.hasStandaloneCA ?? false
            bridge = active
        } else {
            guard let target = config.instances.first(where: { $0.isStandalone }) else {
                return .configuration
            }
            instanceId = target.id
            isTemporary = true
            let startEpoch = lifecycleEpoch
            do {
                // Core's prepare materializes `instances/<id>/instance.toml`
                // without changing the persisted active instance.
                let prepared = try config.prepare(instanceID: target.id)
                hasCA = prepared.hasStandaloneCA
                bridge = try await environment.makeBridge(for: prepared)
            } catch {
                return (error as? BootstrapError) ?? .bridgeUnavailable(.internal)
            }
            guard !isRevoked, lifecycleEpoch == startEpoch, standaloneFlowSession == nil else {
                bridge.stopHostMonitor()
                return .bridgeUnavailable(.cancelled)
            }
        }

        let model = StandalonePairingFlowModel(
            bridge: bridge,
            hasCA: hasCA,
            actions: makeStandalonePairingActions()
        )
        let session = StandalonePairingFlowSession(
            instanceId: instanceId,
            isTemporary: isTemporary,
            mode: mode,
            epoch: lifecycleEpoch,
            bridge: bridge,
            model: model
        )
        standaloneFlowSession = session
        installPairingBridgeCallback(bridge)
        presentation.showsStandalonePairing = true
        presentation.standalonePairingIsRoot = mode == .root
        appLog.log(
            .notice,
            .pairing,
            "standalone.pairing.opened",
            fields: ["mode": isTemporary ? "temporary" : "active"]
        )
        if let initialURL {
            await model.handleOpenURL(initialURL)
        }
        return nil
    }

    /// The unpaired Standalone root opens the same container inline. A failure
    /// is reported to the root instead of leaving it on a spinner.
    func openStandalonePairingRoot() async {
        standalonePairingRootError = nil
        if let code = await beginStandalonePairingFlow(presentation: .root) {
            standalonePairingRootError = code
            appLog.log(
                .error,
                .pairing,
                "standalone.pairing.rootOpenFailed",
                fields: ["code": code.logToken]
            )
        }
    }

    /// Back / cancel / identity loss: cancel any in-flight attempt and destroy the
    /// temporary bridge. The persisted active instance is never changed.
    func cancelStandalonePairingFlow() async {
        guard let session = standaloneFlowSession else {
            presentation.dismissStandalonePairing()
            return
        }
        standaloneFlowSession = nil
        presentation.dismissStandalonePairing()
        await session.teardown()
        appLog.log(.notice, .pairing, "standalone.pairing.cancelled")
    }

    /// Back from the unpaired Standalone root. The pairing container is torn down
    /// first, then the shell switches to the Cloud instance. No Standalone instance
    /// data is removed, and no Standalone activation is persisted: only the
    /// explicit user-initiated switch to Cloud is written.
    func cancelStandalonePairingRoot() async {
        await cancelStandalonePairingFlow()
        guard activeInstance?.isStandalone == true,
              let config = environment.configuration,
              let cloud = config.instances.first(where: { !$0.isStandalone }) else {
            return
        }
        if let code = await switchInstance(id: cloud.id) {
            standaloneSwitchError = code
            appLog.log(
                .error,
                .pairing,
                "standalone.pairing.rootCancelFailed",
                fields: ["code": code.logToken]
            )
            // Not locked in: reopen the pairing surface so the user can retry or
            // keep pairing instead of landing on an empty root.
            await openStandalonePairingRoot()
        }
    }

    /// Synchronous cleanup used by identity-loss transitions that cannot await.
    func discardStandalonePairingSession() {
        guard let session = standaloneFlowSession else {
            presentation.dismissStandalonePairing()
            return
        }
        standaloneFlowSession = nil
        presentation.dismissStandalonePairing()
        Task { await session.teardown() }
    }

    // MARK: - Commit

    private func makeStandalonePairingActions() -> StandalonePairingFlowActions {
        StandalonePairingFlowActions(
            importCA: { [weak self] pem in
                await self?.applyStandalonePairingCredentialChange(pem: pem) ?? .bridgeUnavailable(.unavailable)
            },
            removeCA: { [weak self] in
                await self?.applyStandalonePairingCredentialChange(pem: nil) ?? .bridgeUnavailable(.unavailable)
            }
        )
    }

    /// A temporary Standalone bridge is not the runtime's active bridge, so its
    /// projection changes need the same reconciliation hook the active bridge
    /// already has. The activation fence keeps a stale bridge's late snapshot
    /// from acting on a replaced runtime.
    private func installPairingBridgeCallback(_ pairingBridge: AppStateBridge) {
        guard pairingBridge !== bridge else { return }
        let generation = activationGeneration
        pairingBridge.onProjectionChanged = { [weak self] in
            guard let self, self.activationGeneration == generation else { return }
            self.reconcilePairingProjection()
        }
    }

    /// CA import/removal writes the Standalone instance config and reloads only
    /// that bridge: the temporary bridge is rebuilt and re-handed to the flow;
    /// an already-active Standalone bridge is reloaded through one activation
    /// replacement so Core re-reads the trust root.
    private func applyStandalonePairingCredentialChange(pem: String?) async -> BootstrapError? {
        guard let session = standaloneFlowSession,
              let config = environment.configuration else { return .configuration }
        do {
            if let pem {
                _ = try config.importCA(instanceID: session.instanceId, pem: pem)
            } else {
                _ = try config.removeCA(instanceID: session.instanceId)
            }
        } catch {
            return (error as? BootstrapError) ?? .configuration
        }
        let hasCA = config.instances.first(where: { $0.id == session.instanceId })?
            .hasStandaloneCA ?? false
        if session.isTemporary {
            guard let prepared = try? config.prepare(instanceID: session.instanceId) else {
                return .configuration
            }
            let oldBridge = session.bridge
            let newBridge: AppStateBridge
            do {
                newBridge = try await environment.makeBridge(for: prepared)
            } catch {
                return (error as? BootstrapError) ?? .bridgeUnavailable(.internal)
            }
            session.replaceBridge(newBridge, hasCA: hasCA)
            installPairingBridgeCallback(newBridge)
            oldBridge?.closeConversation()
            await oldBridge?.stopHostMonitorAndWait()
            appLog.log(.notice, .pairing, "standalone.pairing.bridgeReloaded", fields: ["cause": "ca"])
            return nil
        }
        // Active Standalone: replace the activation so the live controller opens
        // with the new trust root, then re-hand the new bridge to the open flow.
        if let code = await switchInstance(id: session.instanceId, preservingStandaloneFlow: true) {
            return code
        }
        guard let active = bridge else { return .bridgeUnavailable(.unavailable) }
        session.replaceBridge(active, hasCA: hasCA)
        session.epoch = lifecycleEpoch
        presentation.showsStandalonePairing = true
        presentation.standalonePairingIsRoot = session.mode == .root
        return nil
    }

    /// Called from the projection reconciliation once Core reports a completed
    /// pairing.
    ///
    /// The container is detached before any async commit work starts so one
    /// retained projection cannot begin a second activation switch.
    func completedStandalonePairing(hostId: String) {
        guard let session = standaloneFlowSession else { return }
        // The flow keeps a link that arrived behind the fingerprint prompt
        // queued; a completed pairing cannot use it, so report it instead of
        // dropping it silently (the pairing model's queued-link notice used to
        // cover this before the #179 container replaced the invitation surface).
        let discardedQueuedLink = session.model.hasQueuedLink
        standaloneFlowSession = nil
        presentation.dismissStandalonePairing()
        guard session.isTemporary else {
            // Already on Standalone: no activation change is needed.
            finishPairing(hostId: hostId)
            if discardedQueuedLink { presentNotice(.pairingLinkDiscarded) }
            return
        }
        Task {
            await commitTemporaryStandalonePairing(
                session: session,
                hostId: hostId,
                discardedQueuedLink: discardedQueuedLink
            )
        }
    }

    private func commitTemporaryStandalonePairing(
        session: StandalonePairingFlowSession,
        hostId: String,
        discardedQueuedLink: Bool
    ) async {
        guard !isRevoked, session.epoch == lifecycleEpoch else {
            await session.teardown()
            return
        }
        // Destroy the temporary controller before the committed bridge opens the
        // same instance data directory.
        await session.teardown()
        // The only place the flow persists the activation: Core already reported
        // PairingOutcome::Completed, and `switchInstance` persists after it has a
        // usable bridge (no early write, no polluted selection on failure).
        if let code = await switchInstance(id: session.instanceId) {
            standaloneSwitchError = code
            appLog.log(
                .error,
                .pairing,
                "standalone.pairing.activateFailed",
                fields: ["code": code.logToken]
            )
            return
        }
        finishPairing(hostId: hostId)
        if discardedQueuedLink { presentNotice(.pairingLinkDiscarded) }
        appLog.log(.notice, .pairing, "standalone.pairing.committed")
    }
}
