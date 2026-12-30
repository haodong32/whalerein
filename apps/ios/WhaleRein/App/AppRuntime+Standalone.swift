// Temporary Standalone pairing flow over the runtime's bridge lifecycle.
//
// Entering the pairing flow from the Cloud welcome page must not switch the
// persisted active instance: the shell materializes the Standalone instance
// config without selecting it, opens an in-memory bridge and destroys it again
// on back/cancel. Only a completed Core pairing persists `activate("standalone")`
// and replaces the runtime activation.
//
// The session value itself lives in `StandalonePairingSession.swift`.

import Foundation
import WhaleReinMobile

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
    ///
    /// If Core already committed a pairing and the flow is only holding on the
    /// brief "Paired" confirmation, flushing completion instead of tearing down
    /// guarantees an early dismissal never abandons activation.
    func cancelStandalonePairingFlow() async {
        guard let session = standaloneFlowSession else {
            presentation.dismissStandalonePairing()
            return
        }
        if let hostId = session.model.completedHostId {
            detachCompletedStandalonePairing(
                session: session,
                hostId: hostId,
                discardedQueuedLink: session.model.hasQueuedLink
            )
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
    /// The completed flow stays on screen for a short hold so its "Paired"
    /// confirmation is actually visible; the container is then detached before
    /// any async commit work starts, so one retained projection cannot begin a
    /// second activation switch. The hold is safe because the flow consumes its
    /// pairing projection exactly once (`attemptStarted`), so this completion
    /// cannot be delivered twice.
    func completedStandalonePairing(hostId: String) {
        guard let session = standaloneFlowSession else { return }
        // The flow keeps a link that arrived behind the fingerprint prompt
        // queued; a completed pairing cannot use it. Capture that at the moment
        // of completion, before the confirmation hold below lets anything else
        // touch the flow state.
        let discardedQueuedLink = session.model.hasQueuedLink
        Task { @MainActor in
            try? await Task.sleep(for: Self.pairedConfirmationHold)
            // A cancel, lifecycle reset or newer flow replaced this session
            // while the confirmation was on screen; it owns the teardown now.
            guard standaloneFlowSession === session else { return }
            detachCompletedStandalonePairing(
                session: session,
                hostId: hostId,
                discardedQueuedLink: discardedQueuedLink
            )
        }
    }

    /// How long the completed pairing stays presented so the flow can show the
    /// "Paired" checkmark before the paired workspace takes over.
    private static let pairedConfirmationHold = Duration.milliseconds(900)

    private func detachCompletedStandalonePairing(
        session: StandalonePairingFlowSession,
        hostId: String,
        discardedQueuedLink: Bool
    ) {
        // A queued link the completed pairing cannot use is reported instead of
        // dropped silently (the pairing model's queued-link notice used to cover
        // this before the #179 container replaced the invitation surface).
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
