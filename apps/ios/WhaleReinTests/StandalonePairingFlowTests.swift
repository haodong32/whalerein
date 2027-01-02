// Temporary Standalone bridge lifecycle for the pairing container.
//
// Entering the flow from Cloud must materialize `instances/standalone/instance.toml`
// without writing `app.active_instance`, hold an in-memory bridge, reload that
// bridge alone after a CA change, destroy it on back/cancel, and persist the
// activation only after Core reports a completed pairing. These tests use the
// real configuration document and real live bridges.
//
// Core owns the pairing attempt: the flow only reads `ShellSnapshot.pairing` and
// forwards `PairingSubmit` / `PairingDecide` / `PairingCancel`. The terminal
// projection is published here through the DEBUG submit seam so the runtime's
// real reconciliation path stays under test without a network Host.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Standalone pairing temp bridge")
@MainActor
struct StandalonePairingFlowTests {
    /// Self-signed test CA (not a secret) accepted by Core's PEM validation.
    private static let testCAPEM = """
    -----BEGIN CERTIFICATE-----
    MIIBazCCARKgAwIBAgIUCYEJf6AWvrWHzQnqALYWDNrwYfgwCgYIKoZIzj0EAwIw
    HDEaMBgGA1UEAwwRV2hhbGVSZWluIFRlc3QgQ0EwHhcNMjYxMTE0MDQzMDA2WhcN
    MzYxMTExMDQzMDA2WjAcMRowGAYDVQQDDBFXaGFsZVJlaW4gVGVzdCBDQTBZMBMG
    ByqGSM49AgEGCCqGSM49AwEHA0IABIDzEtmehsRaR0Vx65NWD4y1kflMTDFblTA8
    64kOENsLgnPx+O1z8BV4JzL5+wqRd/gcxvR5WULQOuxjCoDpm4ejMjAwMB0GA1Ud
    DgQWBBQ0nEJTr/TR1J9+vLqmx9euDviHNzAPBgNVHRMBAf8EBTADAQH/MAoGCCqG
    SM49BAMCA0cAMEQCIEyFy7p0NegnWrzl41pLP89cCp9itTXSeJ8I13iKpm28AiAR
    kg3kmwrRgJT2uxIVgusk+cBIKzWjxMwkC7uvy8RsrQ==
    -----END CERTIFICATE-----
    """

    private static let invitation =
        "whalerein://pair?v=1&access=https%3A%2F%2Fstudio-mac.access.whalerein.test&token=fixturetoken1234&host=studio-mac"
    private static let secondInvitation =
        "whalerein://pair?v=1&access=https%3A%2F%2Fstudio-mac.access.whalerein.test&token=fixturetoken5678&host=studio-mac"
    private static let malformedInvitation = "whalerein://pair?token=short"

    private func makeDirectory() throws -> URL {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinPairingFlow-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory
    }

    private func makeCloudRuntime() async throws -> (AppRuntime, URL) {
        let directory = try makeDirectory()
        let runtime = try #require(await AppRuntime.bootstrap(arguments: [], dataDirectory: directory))
        #expect(runtime.activeInstance?.id == "cloud-production")
        return (runtime, directory)
    }

    private func waitUntil(
        timeout: Duration = .seconds(10),
        _ condition: @MainActor () -> Bool
    ) async -> Bool {
        let deadline = ContinuousClock.now + timeout
        while ContinuousClock.now < deadline {
            if condition() { return true }
            try? await Task.sleep(for: .milliseconds(20))
        }
        return condition()
    }

    private func waitForPrompt(
        _ model: StandalonePairingFlowModel,
        timeout: Duration = .seconds(10)
    ) async -> Bool {
        await waitUntil(timeout: timeout) { model.prompt != nil }
    }

    private func waitForOutcome(
        _ bridge: AppStateBridge,
        timeout: Duration = .seconds(10)
    ) async -> Bool {
        await waitUntil(timeout: timeout) { bridge.shell?.pairing.outcome != nil }
    }

    private func instanceConfigURL(_ runtime: AppRuntime) throws -> URL {
        let config = try #require(runtime.environment.configuration)
        let standalone = try #require(config.instances.first(where: { $0.isStandalone }))
        return standalone.configPath
    }

    /// Publish one Core projection the way the Rust attempt would.
    ///
    /// This is the DEBUG seam boundary: it replaces only the Rust network
    /// attempt, while the flow and the runtime still consume a real
    /// `ShellSnapshot` through the real reconciliation path.
    private func publishPairing(
        _ bridge: AppStateBridge,
        loading: Bool = false,
        prompt: AppPairingPrompt? = nil,
        hostId: String? = nil,
        code: String? = nil,
        failure: PairingFailure? = nil
    ) {
        guard var shell = bridge.shell else {
            Issue.record("the bridge has no shell projection to update")
            return
        }
        shell.revision += 1
        shell.pairing = PairingSnapshot(
            loading: loading,
            prompt: prompt,
            outcome: (hostId == nil && code == nil)
                ? nil
                : AppPairingOutcome(hostId: hostId, code: code, failure: failure)
        )
        bridge.apply(.shell(shell))
    }

    private var projectedPrompt: AppPairingPrompt {
        AppPairingPrompt(
            hostId: "studio-mac",
            accessUrl: "https://studio-mac.access.whalerein.test",
            fingerprint: String(repeating: "ab", count: 32),
            fingerprintDisplay: "ABAB ABAB",
            displayName: "Studio Mac",
            osFamily: "macOS",
            expiresAtUnixMs: 2_000_000
        )
    }

    // MARK: - Temporary bridge lifecycle

    @Test("entering the flow on Cloud materializes the instance but never persists the switch")
    func temporarySessionDoesNotPersistActiveInstance() async throws {
        let (runtime, directory) = try await makeCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let configPath = try instanceConfigURL(runtime)
        let documentPath = try #require(runtime.environment.configuration?.documentPath)
        // Bootstrap materializes every instance; delete it again to model a
        // Standalone instance that was never prepared on this device.
        try FileManager.default.removeItem(at: configPath)
        #expect(!FileManager.default.fileExists(atPath: configPath.path))

        let code = await runtime.beginStandalonePairingFlow()

        #expect(code == nil)
        let session = try #require(runtime.standaloneFlowSession)
        #expect(session.isTemporary)
        #expect(runtime.presentation.showsStandalonePairing)
        // Materialized for the controller but still selected as Cloud everywhere.
        #expect(FileManager.default.fileExists(atPath: configPath.path))
        #expect(runtime.activeInstance?.id == "cloud-production")
        let reopened = try AppConfigurationStore(documentPath: documentPath)
        #expect(reopened.activeInstance.id == "cloud-production")
    }

    @Test("a CA import reloads only the temporary bridge and still does not switch")
    func caImportReloadsTemporaryBridgeOnly() async throws {
        let (runtime, directory) = try await makeCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let documentPath = try #require(runtime.environment.configuration?.documentPath)
        #expect(await runtime.beginStandalonePairingFlow() == nil)
        let session = try #require(runtime.standaloneFlowSession)
        let firstBridge = try #require(session.bridge)

        await session.model.importCA(pem: Self.testCAPEM)

        #expect(session.model.hasCA)
        #expect(session.bridge !== firstBridge, "the CA import must rebuild the temporary bridge")
        #expect(runtime.activeInstance?.id == "cloud-production")
        let reopened = try AppConfigurationStore(documentPath: documentPath)
        #expect(reopened.activeInstance.id == "cloud-production")

        await session.model.removeCA()
        #expect(!session.model.hasCA)
        #expect(runtime.activeInstance?.id == "cloud-production")
    }

    @Test("a TLS trust failure opens the CA drawer in place instead of dead-ending")
    func tlsFailureOpensCADrawer() async throws {
        let (runtime, directory) = try await makeCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        #expect(await runtime.beginStandalonePairingFlow() == nil)
        let model = try #require(runtime.standaloneFlowSession?.model)
        let bridge = try #require(runtime.standaloneFlowSession?.bridge)
        #if DEBUG
        model.preflightOverride = { _ in Self.securePreflight }
        bridge.dispatchInterceptor = { action, _ in
            guard case .pairingSubmit = action else { return false }
            self.publishPairing(
                bridge,
                code: "tls_untrusted",
                failure: .unavailable
            )
            return true
        }
        #endif

        await model.submitLink(Self.invitation)

        #expect(await waitUntil { model.failureCode == .tlsUntrusted })
        #expect(model.drawer == .ca)
        #expect(model.prompt == nil)
        #expect(runtime.activeInstance?.id == "cloud-production")
    }

    @Test("only a completed pairing persists the Standalone activation and switches the runtime")
    func completedPairingActivatesStandalone() async throws {
        let (runtime, directory) = try await makeCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let documentPath = try #require(runtime.environment.configuration?.documentPath)
        let cloudBridge = try #require(runtime.bridge)
        #expect(await runtime.beginStandalonePairingFlow() == nil)
        let model = try #require(runtime.standaloneFlowSession?.model)
        let bridge = try #require(runtime.standaloneFlowSession?.bridge)
        #if DEBUG
        model.preflightOverride = { _ in Self.securePreflight }
        bridge.dispatchInterceptor = { action, _ in
            guard case .pairingSubmit = action else { return false }
            self.publishPairing(bridge, loading: true, prompt: self.projectedPrompt)
            return true
        }
        #endif

        await model.submitLink(Self.invitation)
        #expect(await waitForPrompt(model), "the fingerprint page must wait for Core's prompt")
        #expect(runtime.activeInstance?.id == "cloud-production")

        #if DEBUG
        bridge.dispatchInterceptor = nil
        #endif
        await model.confirm()
        publishPairing(bridge, hostId: "studio-mac")

        // The completed flow is held on screen briefly so its "Paired" card is
        // actually visible before the container is detached and the activation
        // takes over.
        #expect(await waitUntil { model.isCompleted })
        #expect(
            runtime.standaloneFlowSession != nil,
            "the paired confirmation must stay presented for its hold"
        )
        #expect(runtime.presentation.showsStandalonePairing)
        #expect(
            await waitUntil { runtime.activeInstance?.id == "standalone" },
            "the completed pairing must activate Standalone"
        )
        #expect(!runtime.presentation.showsStandalonePairing)
        #expect(runtime.standaloneFlowSession == nil)
        #expect(runtime.bridge !== cloudBridge)
        let reopened = try AppConfigurationStore(documentPath: documentPath)
        #expect(reopened.activeInstance.id == "standalone")
    }

    @Test("a link queued behind the fingerprint prompt is reported as discarded after pairing")
    func queuedLinkDiscardedAfterCompletedPairing() async throws {
        let (runtime, directory) = try await makeCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        #expect(await runtime.beginStandalonePairingFlow() == nil)
        let model = try #require(runtime.standaloneFlowSession?.model)
        let bridge = try #require(runtime.standaloneFlowSession?.bridge)
        #if DEBUG
        model.preflightOverride = { _ in Self.securePreflight }
        bridge.dispatchInterceptor = { action, _ in
            guard case .pairingSubmit = action else { return false }
            self.publishPairing(bridge, loading: true, prompt: self.projectedPrompt)
            return true
        }
        #endif

        await model.submitLink(Self.invitation)
        #expect(await waitForPrompt(model))
        // A second link arrives while the confirmation page is shown; it is
        // queued and cannot be used after this pairing commits.
        await model.handleOpenURL(URL(string: Self.secondInvitation)!)
        #expect(model.queuedLinkKey == .pairingLinkQueued)

        #if DEBUG
        bridge.dispatchInterceptor = nil
        #endif
        await model.confirm()
        publishPairing(bridge, hostId: "studio-mac")

        #expect(
            await waitUntil { runtime.activeInstance?.id == "standalone" },
            "the completed pairing must activate Standalone"
        )
        #expect(
            await waitUntil { runtime.notice == .pairingLinkDiscarded },
            "a link that could not be used must be reported, not dropped silently"
        )
    }

    @Test("cancelling the container destroys the temporary bridge and returns to Cloud")
    func cancelDestroysTemporaryBridge() async throws {
        let (runtime, directory) = try await makeCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let documentPath = try #require(runtime.environment.configuration?.documentPath)
        #expect(await runtime.beginStandalonePairingFlow() == nil)
        weak var temporaryBridge = runtime.standaloneFlowSession?.bridge
        #expect(temporaryBridge != nil)

        await runtime.cancelStandalonePairingFlow()

        #expect(runtime.standaloneFlowSession == nil)
        #expect(!runtime.presentation.showsStandalonePairing)
        #expect(runtime.activeInstance?.id == "cloud-production")
        let reopened = try AppConfigurationStore(documentPath: documentPath)
        #expect(reopened.activeInstance.id == "cloud-production")
        #expect(
            await waitUntil { temporaryBridge == nil },
            "the temporary controller must be released on cancel"
        )
    }

    @Test("temporary session teardown releases its controller while the session is still referenced")
    func teardownReleasesTemporaryBridgeBeforeActivationSwitch() async throws {
        let (runtime, directory) = try await makeCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        #expect(await runtime.beginStandalonePairingFlow() == nil)
        let session = try #require(runtime.standaloneFlowSession)
        weak var temporaryBridge = session.bridge
        #expect(temporaryBridge != nil)

        // commitTemporaryStandalonePairing awaits teardown and then switches to
        // the new active bridge while its local `session` is still alive.
        await session.teardown()

        let released = await waitUntil { temporaryBridge == nil }
        #expect(
            released,
            "teardown must release the model's strong bridge before the new activation opens the same instance directory"
        )
        await runtime.cancelStandalonePairingFlow()
    }

    @Test("a deep link in Cloud enters the same container and cancels back to Cloud")
    func deepLinkEntersAndCancelsBackToCloud() async throws {
        let (runtime, directory) = try await makeCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let documentPath = try #require(runtime.environment.configuration?.documentPath)

        await runtime.handleOpenURL(URL(string: Self.malformedInvitation)!)

        let session = try #require(runtime.standaloneFlowSession, "the deep link must open the container")
        #expect(runtime.presentation.showsStandalonePairing)
        #expect(
            await waitUntil { session.model.flowErrorKey != nil },
            "a malformed link must show an inline error from Core's typed parse failure"
        )
        #expect(runtime.activeInstance?.id == "cloud-production")

        await runtime.cancelStandalonePairingFlow()

        #expect(runtime.standaloneFlowSession == nil)
        #expect(!runtime.presentation.showsStandalonePairing)
        #expect(runtime.activeInstance?.id == "cloud-production")
        let reopened = try AppConfigurationStore(documentPath: documentPath)
        #expect(reopened.activeInstance.id == "cloud-production")
    }

    @Test("a CA import followed by retry completes the pairing (self-signed lifecycle)")
    func caImportThenRetryPairs() async throws {
        let (runtime, directory) = try await makeCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let documentPath = try #require(runtime.environment.configuration?.documentPath)
        #expect(await runtime.beginStandalonePairingFlow() == nil)
        let model = try #require(runtime.standaloneFlowSession?.model)
        let firstBridge = try #require(runtime.standaloneFlowSession?.bridge)
        #if DEBUG
        model.preflightOverride = { _ in Self.securePreflight }
        firstBridge.dispatchInterceptor = { action, _ in
            guard case .pairingSubmit = action else { return false }
            self.publishPairing(firstBridge, code: "tls_untrusted", failure: .unavailable)
            return true
        }
        #endif

        await model.submitLink(Self.invitation)
        #expect(await waitUntil { model.failureCode == .tlsUntrusted })
        #expect(model.drawer == .ca)

        await model.importCA(pem: Self.testCAPEM)
        #expect(model.hasCA)
        #expect(model.failureCode == nil, "a successful import clears the TLS failure")
        #expect(runtime.activeInstance?.id == "cloud-production")

        // The CA import rebuilds the temporary bridge; the retry publishes its
        // prompt and then its terminal outcome through the new projection.
        let retryBridge = try #require(runtime.standaloneFlowSession?.bridge)
        #if DEBUG
        retryBridge.dispatchInterceptor = { action, _ in
            guard case .pairingSubmit = action else { return false }
            self.publishPairing(retryBridge, loading: true, prompt: self.projectedPrompt)
            return true
        }
        #endif
        await model.retry()
        #expect(await waitForPrompt(model), "retry must reach the fingerprint page after the CA import")

        #if DEBUG
        retryBridge.dispatchInterceptor = nil
        #endif
        await model.confirm()
        publishPairing(retryBridge, hostId: "studio-mac")
        #expect(
            await waitUntil { runtime.activeInstance?.id == "standalone" },
            "the retried pairing must activate Standalone"
        )
        let reopened = try AppConfigurationStore(documentPath: documentPath)
        #expect(reopened.activeInstance.id == "standalone")
    }

    @Test("cancelling from the fingerprint page of a deep-link flow returns to Cloud")
    func deepLinkFingerprintCancelReturnsToCloud() async throws {
        let (runtime, directory) = try await makeCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let documentPath = try #require(runtime.environment.configuration?.documentPath)
        #expect(await runtime.beginStandalonePairingFlow() == nil)
        let model = try #require(runtime.standaloneFlowSession?.model)
        let bridge = try #require(runtime.standaloneFlowSession?.bridge)
        #if DEBUG
        model.preflightOverride = { _ in Self.securePreflight }
        bridge.dispatchInterceptor = { action, _ in
            guard case .pairingSubmit = action else { return false }
            self.publishPairing(bridge, loading: true, prompt: self.projectedPrompt)
            return true
        }
        #endif
        await model.submitLink(Self.invitation)
        #expect(await waitForPrompt(model))

        // The container's cancel path is what the fingerprint page's Cancel uses.
        await runtime.cancelStandalonePairingFlow()

        #expect(runtime.standaloneFlowSession == nil)
        #expect(!runtime.presentation.showsStandalonePairing)
        #expect(runtime.activeInstance?.id == "cloud-production")
        let reopened = try AppConfigurationStore(documentPath: documentPath)
        #expect(reopened.activeInstance.id == "cloud-production")
    }

    @Test("revocation during the flow clears the container and keeps the Cloud selection")
    func revocationDiscardsTemporarySession() async throws {
        let (runtime, directory) = try await makeCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        #expect(await runtime.beginStandalonePairingFlow() == nil)
        #expect(runtime.standaloneFlowSession != nil)

        runtime.enterRevoked()

        #expect(runtime.standaloneFlowSession == nil)
        #expect(!runtime.presentation.showsStandalonePairing)
        #expect(runtime.activeInstance?.id == "cloud-production")
        #expect(runtime.isRevoked)
    }

    @Test("a projected revoked outcome routes the runtime to the revoked state")
    func projectedRevokedOutcomeRoutesToRevoked() async throws {
        let (runtime, directory) = try await makeCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        #expect(await runtime.beginStandalonePairingFlow() == nil)
        let model = try #require(runtime.standaloneFlowSession?.model)
        let bridge = try #require(runtime.standaloneFlowSession?.bridge)
        #if DEBUG
        model.preflightOverride = { _ in Self.securePreflight }
        bridge.dispatchInterceptor = { action, _ in
            guard case .pairingSubmit = action else { return false }
            self.publishPairing(bridge, code: "revoked", failure: .revoked)
            return true
        }
        #endif

        await model.submitLink(Self.invitation)

        #expect(await waitUntil { runtime.isRevoked })
        #expect(runtime.standaloneFlowSession == nil)
    }

    @Test("a projected protocol upgrade routes the runtime to the upgrade state")
    func projectedProtocolUpgradeRoutesToUpgrade() async throws {
        let (runtime, directory) = try await makeCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        #expect(await runtime.beginStandalonePairingFlow() == nil)
        let model = try #require(runtime.standaloneFlowSession?.model)
        let bridge = try #require(runtime.standaloneFlowSession?.bridge)
        #if DEBUG
        model.preflightOverride = { _ in Self.securePreflight }
        bridge.dispatchInterceptor = { action, _ in
            guard case .pairingSubmit = action else { return false }
            self.publishPairing(
                bridge,
                code: "protocol_version_incompatible",
                failure: .protocolVersionIncompatible
            )
            return true
        }
        #endif

        await model.submitLink(Self.invitation)

        #expect(await waitUntil { runtime.rootState == .upgradeRequired(.protocolIncompatible) })
    }

    // MARK: - Manual-link drawer

    private func makeFlowModel() throws -> StandalonePairingFlowModel {
        StandalonePairingFlowModel(
            bridge: try AppStateBridge.scenario("conversation.idle-ready"),
            hasCA: false,
            actions: StandalonePairingFlowActions(
                importCA: { _ in nil },
                removeCA: { nil }
            )
        )
    }

    @Test("a pairing link opened while the fingerprint page is shown keeps the confirmation")
    func linkDuringConfirmationKeepsPrompt() async throws {
        let model = try makeFlowModel()
        await model.submitLink(Self.invitation)
        #expect(await waitForPrompt(model))
        let projected = model.prompt

        await model.handleOpenURL(URL(string: Self.secondInvitation)!)

        #expect(model.prompt == projected, "the fingerprint page must stay while another link is queued")
        #expect(model.failureCode == nil, "a queued link must not surface a pairing failure")
        #expect(model.queuedLinkKey == .pairingLinkQueued, "the queued link must stay visible")
        await model.cancelConfirmation()
    }

    @Test("a second submission while preflight is still running is ignored")
    func secondSubmitDuringPreflightIsIgnored() async throws {
        let model = try makeFlowModel()
        let gate = PreflightGate()
        #if DEBUG
        model.preflightOverride = { _ in
            await gate.waitForRelease()
            return Self.securePreflight
        }
        #endif

        model.updateInvitation(Self.invitation)
        let first = Task { await model.submit() }
        #expect(await gate.waitUntilWaiting(), "the preflight seam must be in flight")
        #expect(model.isBusy, "an in-flight preflight must disable a second submit")

        // With a single-flight flow this returns without starting a second
        // preflight; it must not suspend on the gate.
        var secondReturned = false
        let second = Task {
            await model.submit()
            secondReturned = true
        }
        let bounded = await waitUntil(timeout: .seconds(3)) { secondReturned }
        gate.release()
        await first.value
        await second.value

        #expect(bounded, "a second submission must return while preflight is in flight")
        #expect(await waitForPrompt(model))
        #expect(model.failureCode == nil)
        await model.cancelConfirmation()
    }

    @Test("the runtime bridge reload keeps a link that is already queued")
    func replaceBridgePreservesQueuedLink() async throws {
        let model = try makeFlowModel()
        await model.submitLink(Self.invitation)
        #expect(await waitForPrompt(model))
        await model.handleOpenURL(URL(string: Self.secondInvitation)!)
        #expect(model.queuedLinkKey == .pairingLinkQueued)

        // A CA change reloads the bridge while the link is still queued.
        model.replaceBridge(try AppStateBridge.scenario("conversation.idle-ready"), hasCA: true)

        #expect(
            model.queuedLinkKey == .pairingLinkQueued,
            "a bridge reload must not silently drop the queued link"
        )
        await model.cancelConfirmation()
    }

    @Test("a link queued during a CA change is submitted after the reload, not dropped")
    func linkQueuedDuringCAChangeIsDrained() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let gate = PreflightGate()
        var model: StandalonePairingFlowModel?
        let flow = StandalonePairingFlowModel(
            bridge: bridge,
            hasCA: false,
            actions: StandalonePairingFlowActions(
                importCA: { _ in
                    await gate.waitForRelease()
                    // The runtime rewrites the instance config and rebuilds the
                    // bridge while the CA change is in flight, then hands the new
                    // bridge back to the flow.
                    model?.replaceBridge(bridge, hasCA: true)
                    return nil
                },
                removeCA: { nil }
            )
        )
        model = flow

        let importTask = Task { await flow.importCA(pem: Self.testCAPEM) }
        #expect(await waitUntil { flow.isCAWorking }, "the CA change must be in flight")
        await flow.handleOpenURL(URL(string: Self.secondInvitation)!)
        #expect(flow.queuedLinkKey == .pairingLinkQueued)

        gate.release()
        await importTask.value

        #expect(flow.queuedLinkKey == nil, "the queued link must be drained, not dropped")
        #expect(await waitForPrompt(flow), "the queued link must start its pairing attempt")
        await flow.cancelConfirmation()
    }

    @Test("typing in the manual-link drawer clears the previous validation error")
    func typingClearsFlowValidationError() async throws {
        let model = try makeFlowModel()
        let bridge = try #require(model.bridgeForTesting)
        model.updateInvitation(Self.malformedInvitation)
        await model.submit()
        // No runtime drives this bare flow model, so the test plays the
        // reconciliation role once Core has published the terminal projection.
        #expect(await waitForOutcome(bridge))
        _ = model.applyPairingProjection()
        #expect(model.flowErrorKey != nil)

        model.updateInvitation("")

        #expect(model.flowErrorKey == nil)
    }

    @Test("a valid manual-link submission closes the link drawer when the fingerprint prompt arrives")
    func validManualLinkDismissesDrawerForPrompt() async throws {
        let model = try makeFlowModel()
        model.showDrawer(.link)
        model.updateInvitation(Self.invitation)
        #expect(model.drawer == .link, "precondition: the manual-link sheet is open before submission")

        await model.submit()
        #expect(await waitForPrompt(model), "the valid link must reach the confirmation prompt")
        // The runtime reconciles every pairing projection change; mirror that
        // push so the bare model sees the prompt the way the container does.
        _ = model.applyPairingProjection()

        #expect(
            model.drawer == nil,
            "the link drawer must not stay over the fingerprint confirmation"
        )
        #expect(
            model.prompt != nil,
            "the prompt itself must stay visible after the sheet clears"
        )
    }

    @Test("a malformed manual link keeps the validation error visible instead of a link drawer over it")
    func malformedManualLinkShowsErrorWithoutLinkDrawer() async throws {
        let model = try makeFlowModel()
        let bridge = try #require(model.bridgeForTesting)
        model.showDrawer(.link)
        model.updateInvitation(Self.malformedInvitation)
        #expect(model.drawer == .link, "precondition: the manual-link sheet is open before submission")

        await model.submit()
        #expect(await waitForOutcome(bridge), "Core must publish the typed parse failure")
        _ = model.applyPairingProjection()

        #expect(model.flowErrorKey != nil, "the malformed link must keep its validation copy")
        #expect(
            model.drawer == nil,
            "the validation notice must not be hidden behind the link drawer"
        )
    }

    @Test("a server-mismatch conflict closes the link drawer so the mismatch notice is visible")
    func manualLinkServerMismatchDismissesLinkDrawer() async throws {
        let model = try makeFlowModel()
        #if DEBUG
        model.preflightOverride = { _ in
            InvitationPreflight(
                accessOrigin: "https://studio-mac.access.whalerein.test/",
                hostId: "studio-mac",
                isInsecureHttp: false,
                isLocalNetwork: false,
                conflictsWithBoundOrigin: "https://other.access.whalerein.test/"
            )
        }
        #endif
        model.showDrawer(.link)
        model.updateInvitation(Self.invitation)
        #expect(model.drawer == .link, "precondition: the manual-link sheet is open before submission")

        await model.submit()

        #expect(model.flowErrorKey == .standalonePairingServerMismatchTitle)
        #expect(model.serverMismatchOrigin == "https://other.access.whalerein.test/")
        #expect(
            model.drawer == nil,
            "the bound-origin mismatch must not be hidden behind the link drawer"
        )
    }

    @Test("the manual-link drawer cannot reopen over the prompt and Continue stays unavailable")
    func manualLinkCannotReopenOverPrompt() async throws {
        let model = try makeFlowModel()
        model.showDrawer(.link)
        model.updateInvitation(Self.invitation)
        await model.submit()
        #expect(await waitForPrompt(model))
        _ = model.applyPairingProjection()

        model.showDrawer(.link)

        #expect(model.prompt != nil)
        #expect(
            model.drawer == nil,
            "the fingerprint page owns the flow; a dead link drawer must not reopen over it"
        )
        #expect(
            !model.canSubmitInvitation,
            "Continue must not re-enable while the confirmation page is showing"
        )
        await model.cancelConfirmation()
    }

    @Test("a CA file that cannot be read surfaces the configuration error copy")
    func unreadableCAFileSurfacesError() throws {
        let model = try makeFlowModel()
        #expect(model.errorKey == nil)

        model.reportCAImportFailure()

        #expect(model.errorKey == .errorConfiguration)
    }

    @Test("an invalid pasted clipboard value reports the clipboard hint and typing clears it")
    func invalidClipboardValueReportsHint() async throws {
        let model = try makeFlowModel()

        await model.useClipboard("this is not a pairing link")

        #expect(model.flowErrorKey == .standalonePairingClipboardInvalid)
        model.updateInvitation("")
        #expect(model.flowErrorKey == nil)
    }

    @Test("the manual-link drawer delegates paste and validation to the flow model")
    func drawerPasteDelegatesToFlowModel() throws {
        let flow = try source("Views/StandalonePairingFlowView.swift")
        #expect(
            !flow.contains("pasteboardError"),
            "the view must not keep local pasteboard error state that can shadow model errors"
        )
        #expect(flow.contains("model.updateInvitation(PlatformPasteboard.string ?? \"\")"))
        #expect(flow.contains("StandalonePairingLinkDrawer("))

        let chrome = try source("Views/StandalonePairingChrome.swift")
        #expect(!chrome.contains("pasteboardError"))
        #expect(chrome.contains("standalone.paste"))
    }

    // MARK: - Fixtures

    private static let securePreflight = InvitationPreflight(
        accessOrigin: "https://studio-mac.access.whalerein.test/",
        hostId: "studio-mac",
        isInsecureHttp: false,
        isLocalNetwork: false,
        conflictsWithBoundOrigin: nil
    )

    private static func appSourceRoot() -> URL? {
        var directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        for _ in 0..<4 {
            let candidate = directory.appendingPathComponent("WhaleRein", isDirectory: true)
            if FileManager.default.fileExists(atPath: candidate.path) {
                return candidate
            }
            directory.deleteLastPathComponent()
        }
        return nil
    }

    private func source(_ relativePath: String) throws -> String {
        let root = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        return try String(contentsOf: root.appendingPathComponent(relativePath), encoding: .utf8)
    }
}

/// One-shot async gate for the DEBUG preflight seam. Supports several waiters so
/// a regression that starts a second preflight cannot deadlock the test run.
@MainActor
private final class PreflightGate {
    private var continuations: [CheckedContinuation<Void, Never>] = []
    private var released = false

    func waitForRelease() async {
        if released { return }
        await withCheckedContinuation { continuation in
            continuations.append(continuation)
        }
    }

    func waitUntilWaiting(timeout: Duration = .seconds(5)) async -> Bool {
        let deadline = ContinuousClock.now + timeout
        while ContinuousClock.now < deadline {
            if !continuations.isEmpty { return true }
            await Task.yield()
        }
        return false
    }

    func release() {
        released = true
        let waiting = continuations
        continuations = []
        for continuation in waiting {
            continuation.resume()
        }
    }
}
