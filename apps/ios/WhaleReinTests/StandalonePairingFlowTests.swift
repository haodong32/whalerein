// Temporary Standalone bridge lifecycle for the pairing container.
//
// Entering the flow from Cloud must materialize `instances/standalone/instance.toml`
// without writing `app.active_instance`, hold an in-memory bridge, reload that
// bridge alone after a CA change, destroy it on back/cancel, and persist the
// activation only after Core reports a completed pairing. These tests use the
// real configuration document and real live bridges.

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

    private func instanceConfigURL(_ runtime: AppRuntime) throws -> URL {
        let config = try #require(runtime.environment.configuration)
        let standalone = try #require(config.instances.first(where: { $0.isStandalone }))
        return standalone.configPath
    }

    private var pairingPrompt: PairingPrompt {
        PairingPrompt(
            hostId: "studio-mac",
            accessURL: URL(string: "https://studio-mac.access.whalerein.test")!,
            fingerprint: "fingerprint",
            fingerprintDisplay: "Fingerprint",
            displayName: "Studio Mac",
            osFamily: "macOS",
            expiresAt: Date(timeIntervalSince1970: 2_000)
        )
    }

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
        #if DEBUG
        model.pairing.pairOverride = { _ in throw SessionServiceError(.tlsUntrusted) }
        #endif

        await model.submitLink(Self.invitation)

        #expect(model.failureCode == .tlsUntrusted)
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
        #if DEBUG
        let prompt = pairingPrompt
        model.pairing.pairOverride = { _ in prompt }
        model.pairing.decideOverride = { _, _ in }
        #endif

        await model.submitLink(Self.invitation)
        #expect(model.prompt != nil, "the fingerprint confirmation must be driven by preflight + prompt")

        await model.confirm()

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

    @Test("a deep link in Cloud enters the same container and cancels back to Cloud")
    func deepLinkEntersAndCancelsBackToCloud() async throws {
        let (runtime, directory) = try await makeCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let documentPath = try #require(runtime.environment.configuration?.documentPath)

        await runtime.handleOpenURL(URL(string: Self.malformedInvitation)!)

        let session = try #require(runtime.standaloneFlowSession, "the deep link must open the container")
        #expect(runtime.presentation.showsStandalonePairing)
        #expect(session.model.flowErrorKey != nil, "a malformed link must show an inline error")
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
        #if DEBUG
        model.pairing.pairOverride = { _ in throw SessionServiceError(.tlsUntrusted) }
        #endif

        await model.submitLink(Self.invitation)
        #expect(model.failureCode == .tlsUntrusted)
        #expect(model.drawer == .ca)

        await model.importCA(pem: Self.testCAPEM)
        #expect(model.hasCA)
        #expect(model.failureCode == nil, "a successful import clears the TLS failure")
        #expect(runtime.activeInstance?.id == "cloud-production")

        #if DEBUG
        let prompt = pairingPrompt
        model.pairing.pairOverride = { _ in prompt }
        model.pairing.decideOverride = { _, _ in }
        #endif
        await model.retry()
        #expect(model.prompt != nil, "retry must reach the fingerprint page after the CA import")

        await model.confirm()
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
        #if DEBUG
        let prompt = pairingPrompt
        model.pairing.pairOverride = { _ in prompt }
        model.pairing.decideOverride = { _, _ in }
        #endif
        await model.submitLink(Self.invitation)
        #expect(model.prompt != nil)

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

    // MARK: - Manual-link drawer

    private func makeFlowModel() throws -> StandalonePairingFlowModel {
        StandalonePairingFlowModel(
            bridge: try AppStateBridge.scenario("conversation.idle-ready"),
            hasCA: false,
            actions: StandalonePairingFlowActions(
                importCA: { _ in nil },
                removeCA: { nil },
                onCompleted: { _ in },
                onAccessLoss: { _ in }
            )
        )
    }

    @Test("typing in the manual-link drawer clears the previous validation error")
    func typingClearsFlowValidationError() async throws {
        let model = try makeFlowModel()
        model.updateInvitation(Self.malformedInvitation)
        await model.submit()
        #expect(model.flowErrorKey != nil)

        model.updateInvitation("")

        #expect(model.flowErrorKey == nil)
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
