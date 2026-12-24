// Regressions for B-48 on iOS: when Core's authoritative shell reports that a
// Cloud session (or Standalone Host pairing) ended outside an explicit local
// action — a 401 discovered by any refresh, account disable, revoked session,
// removed installation, or remote forget — the runtime and Cloud model must
// leave the paired workbench and return to the account/invitation root instead
// of stranding a Retry that cannot succeed.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Shell session-end reconciliation")
@MainActor
struct CloudSessionEndedReconciliationTests {
    private let cloudJSON = """
    {
      "host_id": "studio-mac",
      "active_session": "",
      "cloud_signed_in": true,
      "sessions": []
    }
    """

    private let standaloneJSON = """
    {
      "host_id": "studio-mac",
      "active_session": "",
      "sessions": []
    }
    """

    private func makeRuntime(
        activeInstance: FixtureInstance,
        json: String
    ) throws -> (AppRuntime, URL) {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinSessionEnd-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let configuration = AppComposition.makeFixtureConfigurationStore(
            dataDirectory: directory,
            activeInstance: activeInstance
        )
        let bridge = try AppStateBridge.fixture(json)
        bridge.shellInstanceDirectory = directory
        let environment = AppEnvironment(
            appVersion: "0.1.0-test",
            dataDirectory: directory,
            scenario: .normal,
            clock: SystemClock(),
            uuid: UUID.init,
            configuration: configuration,
            activeInstance: configuration.activeInstance,
            usesFixtures: true,
            bridgeFactory: { _ in try AppStateBridge.fixture(json) },
            backgroundExecution: FakeBackgroundExecutionProvider()
        )
        return (AppRuntime(environment: environment, bridge: bridge), directory)
    }

    private func waitUntil(
        _ condition: @MainActor () -> Bool,
        timeout: Duration = .seconds(2)
    ) async -> Bool {
        let deadline = ContinuousClock.now + timeout
        while ContinuousClock.now < deadline {
            if condition() { return true }
            try? await Task.sleep(for: .milliseconds(10))
        }
        return condition()
    }

    /// Put a Cloud fixture runtime into the paired form the live app shows
    /// after pairing and signing in. The fixture backend always reports
    /// `signed_in: false`, so the test applies the paired shell Core reports
    /// for a real paired installation. Revisions are left unchanged so a later
    /// authoritative Core snapshot still supersedes the synthetic one.
    private func makePairedCloudRuntime() async throws -> (AppRuntime, URL, AppStateBridge, CloudSignInModel) {
        let (runtime, directory) = try makeRuntime(
            activeInstance: .cloudProduction,
            json: cloudJSON
        )
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let cloud = try #require(runtime.cloudSignIn)
        var paired = try #require(bridge.shell)
        #expect(!paired.hosts.isEmpty, "fixture must seed a paired Host row")
        paired.auth = .paired
        paired.accountState = "signed_in"
        paired.accountPhase = .signedIn
        paired.deviceAccess = "ready"
        paired.deviceAccessState = .ready
        paired.remoteSignoutPending = false
        bridge.apply(.shell(paired))
        runtime.refreshPairedState()
        #expect(runtime.isPaired)
        #expect(runtime.rootContent == .paired)
        return (runtime, directory, bridge, cloud)
    }

    @Test("a shell 401 that ends the Cloud session leaves the paired root for the welcome")
    func shellSignedOutReconcilesPairedCloudSession() async throws {
        let (runtime, directory, bridge, cloud) = try await makePairedCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        var signedOut = try #require(bridge.shell)
        signedOut.auth = .signedOut
        signedOut.accountState = "signed_out"
        signedOut.accountPhase = .signedOut
        signedOut.deviceAccess = "sign_in_required"
        signedOut.deviceAccessState = .signInRequired
        signedOut.hosts = []
        signedOut.cloud.account = nil
        signedOut.cloud.directory = []
        signedOut.cloud.logoutPending = true
        bridge.apply(.shell(signedOut))

        #expect(
            runtime.rootContent == .cloudSignIn,
            "a paired runtime whose Cloud session ended must return to the account root"
        )
        #expect(!runtime.isPaired)
        #expect(runtime.conversation == nil)
        #expect(cloud.phase == .signedOut)
        #expect(cloud.account == nil, "the stale Cloud account must not outlive the session")
        #expect(cloud.errorCode == nil, "an authoritative session end is not a local failure")
        #expect(cloud.logoutPending, "Core's pending remote sign-out must carry through")
    }

    @Test("a shell that keeps the Cloud account but loses the Host pairing returns to the directory")
    func shellUnpairedKeepsSignedInAccount() async throws {
        let (runtime, directory, bridge, cloud) = try await makePairedCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let account = try #require(cloud.account)
        let generation = cloud.directoryGeneration

        var unpaired = try #require(bridge.shell)
        unpaired.auth = .signedIn
        unpaired.hosts = []
        bridge.apply(.shell(unpaired))

        #expect(runtime.rootContent == .cloudSignIn)
        #expect(!runtime.isPaired)
        #expect(runtime.conversation == nil)
        #expect(cloud.phase.isSignedIn, "the signed-in account survives a Host pairing loss")
        #expect(cloud.account == account)
        // The fixture shell always reports `signed_in: false`, so the Core
        // snapshot produced by the directory re-read later flips auth to
        // signed-out (a live shell keeps `signedIn` while the account is
        // retained). Assert the immediate reconcile and that the refresh was
        // started; the eventual session end is covered by the test above.
        let refreshed = await waitUntil {
            cloud.directoryGeneration > generation
        }
        #expect(refreshed, "the directory must be re-read after the Host pairing is gone")
    }

    @Test("a remote Standalone forget routes a paired runtime back to invitation")
    func shellSignedOutResetsPairedStandalone() async throws {
        let (runtime, directory) = try makeRuntime(
            activeInstance: .standalone,
            json: standaloneJSON
        )
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        #expect(runtime.isPaired)
        #expect(runtime.rootContent == .paired)

        var signedOut = try #require(bridge.shell)
        signedOut.auth = .signedOut
        signedOut.hosts = []
        bridge.apply(.shell(signedOut))

        #expect(runtime.rootContent == .standalonePairing)
        #expect(!runtime.isPaired)
        #expect(runtime.conversation == nil)
    }

    @Test("a terminal Host authority loss triggers an authoritative refresh and leaves the paired root")
    func terminalHostAuthorityTriggersReconciliation() async throws {
        let (runtime, directory, bridge, cloud) = try await makePairedCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        var lost = try #require(bridge.shell)
        lost.hosts[0].connectionState = "disconnected"
        lost.hosts[0].connection = .disconnected
        lost.hosts[0].connectionCode = "authority_closed"
        lost.hosts[0].authorityLost = true
        bridge.apply(.shell(lost))

        let reconciled = await waitUntil {
            runtime.rootContent == .cloudSignIn && !runtime.isPaired
        }
        #expect(reconciled, "terminal Host authority loss must re-read the shell and leave the paired root")
        // Core's `Bootstrap`/`RefreshShell` path uses the Cloud directory read as
        // its session-revocation signal (it does not call `/client/me`). This
        // fixture still holds a valid retained account, so the account survives
        // while the pairing does not: the account root is shown, not a signed-out
        // welcome.
        #expect(cloud.phase.isSignedIn, "a valid retained Cloud account survives losing its Host pairing")
        #expect(cloud.account != nil)
        #expect(await waitUntil { !runtime.authorityRecoveryInFlight })
    }

    @Test("a revoked runtime ignores a shell auth change")
    func revokedRuntimeIgnoresShellAuthChange() async throws {
        let (runtime, directory, bridge, cloud) = try await makePairedCloudRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        runtime.enterRevoked()

        var signedOut = try #require(bridge.shell)
        signedOut.auth = .signedOut
        signedOut.hosts = []
        signedOut.cloud.account = nil
        bridge.apply(.shell(signedOut))

        #expect(runtime.rootState == .revoked)
        #expect(runtime.isRevoked)
        #expect(cloud.phase.isSignedIn, "the revoked screen's Forget flow owns the Cloud model reset")
    }

    @Test("a launch with no owned identity clears staged attachments from the previous identity")
    func unownedLaunchClearsOrphanedAttachmentStaging() async throws {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinOrphanAttachments-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let configuration = try AppComposition.makeConfigurationStore(dataDirectory: directory)
        try configuration.activate(id: "standalone")
        let runtime = try #require(
            await AppRuntime.bootstrap(arguments: [], dataDirectory: directory)
        )
        let bridge = try #require(runtime.bridge)
        let downloads = bridge.shellInstanceDirectory.appendingPathComponent(
            AppStorageLocations.attachmentsDirectoryName,
            isDirectory: true
        )
        let orphan = downloads
            .appendingPathComponent("old-session", isDirectory: true)
            .appendingPathComponent("attachment.bin")
        try FileManager.default.createDirectory(
            at: orphan.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        try Data("previous-identity".utf8).write(to: orphan)

        await runtime.launchRestore()

        #expect(!runtime.isPaired)
        #expect(
            !FileManager.default.fileExists(atPath: downloads.path),
            "an unpaired launch must not keep attachments fetched by an earlier identity"
        )
    }

    @Test("a paired launch keeps its attachment staging")
    func ownedPairedLaunchKeepsAttachmentStaging() async throws {
        let (runtime, directory) = try makeRuntime(
            activeInstance: .standalone,
            json: standaloneJSON
        )
        defer { try? FileManager.default.removeItem(at: directory) }
        let bridge = try #require(runtime.bridge)
        let downloads = bridge.shellInstanceDirectory.appendingPathComponent(
            AppStorageLocations.attachmentsDirectoryName,
            isDirectory: true
        )
        let cached = downloads.appendingPathComponent("paired-session/attachment.bin")
        try FileManager.default.createDirectory(
            at: cached.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        try Data("paired-identity".utf8).write(to: cached)

        await runtime.launchRestore()

        #expect(runtime.isPaired)
        #expect(
            FileManager.default.fileExists(atPath: cached.path),
            "a paired Standalone identity still owns its staged attachments"
        )
    }

    @Test("a Cloud launch with a retained account keeps its attachment staging")
    func cloudLaunchWithRetainedAccountKeepsAttachmentStaging() async throws {
        let (runtime, directory) = try makeRuntime(
            activeInstance: .cloudProduction,
            json: cloudJSON
        )
        defer { try? FileManager.default.removeItem(at: directory) }
        let bridge = try #require(runtime.bridge)
        let downloads = bridge.shellInstanceDirectory.appendingPathComponent(
            AppStorageLocations.attachmentsDirectoryName,
            isDirectory: true
        )
        let cached = downloads.appendingPathComponent("cloud-session/attachment.bin")
        try FileManager.default.createDirectory(
            at: cached.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        try Data("cloud-identity".utf8).write(to: cached)

        await runtime.launchRestore()

        #expect(runtime.cloudSignIn?.account != nil)
        #expect(
            FileManager.default.fileExists(atPath: cached.path),
            "a retained Cloud account still owns staged attachments at launch"
        )
    }
}

@Suite("Bridge shell transition callbacks")
@MainActor
struct AppStateBridgeTransitionCallbackTests {
    private func snapshot(_ bridge: AppStateBridge) throws -> ShellSnapshot {
        try #require(bridge.shell)
    }

    @Test("auth callbacks fire once per transition and never for the initial baseline")
    func authCallbackIsEdgeTriggered() throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        var transitions: [AuthState] = []
        bridge.onAuthStateChanged = { transitions.append($0) }
        let initial = try snapshot(bridge)

        var same = initial
        same.revision += 1
        bridge.apply(.shell(same))
        #expect(transitions.isEmpty, "an unchanged snapshot is not a transition")

        var signedOut = initial
        signedOut.revision += 2
        signedOut.auth = .signedOut
        bridge.apply(.shell(signedOut))
        #expect(transitions == [.signedOut])

        var stillSignedOut = signedOut
        stillSignedOut.revision += 1
        bridge.apply(.shell(stillSignedOut))
        #expect(transitions == [.signedOut], "a repeated state must not re-trigger")

        var paired = stillSignedOut
        paired.revision += 1
        paired.auth = .paired
        bridge.apply(.shell(paired))
        #expect(transitions == [.signedOut, .paired])
    }

    @Test("host authority callback fires once when a Host newly enters a terminal code")
    func hostAuthorityCallbackIsEdgeTriggered() throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        var losses = 0
        bridge.onHostAuthorityLost = { losses += 1 }
        var base = try snapshot(bridge)
        #expect(!base.hosts.isEmpty)
        base.revision += 1
        base.hosts[0].connectionState = "connected"
        base.hosts[0].connection = .connected
        base.hosts[0].connectionCode = nil
        base.hosts[0].authorityLost = false
        bridge.apply(.shell(base))
        #expect(losses == 0)

        var terminal = base
        terminal.revision += 1
        terminal.hosts[0].connectionState = "disconnected"
        terminal.hosts[0].connection = .disconnected
        terminal.hosts[0].connectionCode = "authority_closed"
        terminal.hosts[0].authorityLost = true
        bridge.apply(.shell(terminal))
        #expect(losses == 1)

        var sameTerminal = terminal
        sameTerminal.revision += 1
        bridge.apply(.shell(sameTerminal))
        #expect(losses == 1, "a retained terminal code must not loop the recovery refresh")

        var retryable = sameTerminal
        retryable.revision += 1
        retryable.hosts[0].connectionCode = "unavailable"
        retryable.hosts[0].authorityLost = false
        bridge.apply(.shell(retryable))
        #expect(losses == 1, "a retryable connection failure is not terminal authority loss")

        var terminalAgain = retryable
        terminalAgain.revision += 1
        terminalAgain.hosts[0].connectionCode = "unauthorized"
        terminalAgain.hosts[0].authorityLost = true
        bridge.apply(.shell(terminalAgain))
        #expect(losses == 2)
    }
}

@Suite("Cloud sign-in error copy")
@MainActor
struct CloudSignInErrorCopyTests {
    private func catalog() throws -> [String: Any] {
        let root = try #require(
            URL(fileURLWithPath: #filePath)
                .deletingLastPathComponent()
                .deletingLastPathComponent()
                .appendingPathComponent("WhaleRein")
        )
        let data = try Data(contentsOf: root.appendingPathComponent("Resources/Localizable.xcstrings"))
        let json = try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        return try #require(json["strings"] as? [String: Any])
    }

    private func value(_ key: String, _ language: String, in strings: [String: Any]) throws -> String {
        let entry = try #require(strings[key] as? [String: Any])
        let localizations = try #require(entry["localizations"] as? [String: Any])
        let loc = try #require(localizations[language] as? [String: Any])
        let unit = try #require(loc["stringUnit"] as? [String: Any])
        return try #require(unit["value"] as? String)
    }

    @Test("auth-loss codes use Cloud wording instead of Host pairing wording")
    func cloudSignInErrorCopyMapping() throws {
        #expect(L10nKey.errorKey(for: .revoked, surface: .cloudSignIn) == .cloudSessionEnded)
        #expect(L10nKey.errorKey(for: .security, surface: .cloudSignIn) == .cloudSignInFailed)
        #expect(L10nKey.errorKey(for: .invalidInput, surface: .cloudSignIn) == .cloudSignInFailed)
        #expect(L10nKey.errorKey(for: .hostOffline, surface: .cloudSignIn) == .cloudUnavailable)
        #expect(L10nKey.errorKey(for: .timeout, surface: .cloudSignIn) == .cloudUnavailable)
        // The shared mapping stays for codes whose copy already fits and for
        // `.unavailable`, whose Cloud welcome rendering is pinned by a golden.
        #expect(L10nKey.errorKey(for: .unavailable, surface: .cloudSignIn) == .errorUnavailable)
        #expect(L10nKey.errorKey(for: .conflict, surface: .cloudSignIn) == .errorConflict)
        #expect(L10nKey.errorKey(for: .notPaired, surface: .cloudSignIn) == .errorNotPaired)

        let strings = try catalog()
        for language in ["en", "zh-Hans"] {
            let ended = try value("cloud.sessionEnded", language, in: strings)
            #expect(ended.contains("WhaleRein Cloud"))
            #expect(!ended.contains("Pair again") && !ended.contains("配对"),
                    "a Cloud session end is not a Host pairing failure")

            let failed = try value("cloud.signInFailed", language, in: strings)
            #expect(failed.contains("WhaleRein Cloud"))
            #expect(!failed.contains("Host") && !failed.contains("主机"),
                    "a disabled/refused Cloud account is not a Host identity failure")

            let unavailable = try value("cloud.unavailable", language, in: strings)
            #expect(unavailable.contains("WhaleRein Cloud"))
            #expect(!unavailable.contains("Host") && !unavailable.contains("主机"),
                    "Cloud reachability must not blame a Host")

            let review = try value("cloud.hostRemoveReview", language, in: strings)
            #expect(review.contains("WhaleRein Cloud"))
            #expect(language == "zh-Hans" ? review.contains("控制台") : review.contains("console"))
        }
    }

    @Test("Cloud operation surfaces keep Cloud reachability and session-loss copy")
    func cloudServiceErrorCopyMapping() {
        #expect(L10nKey.errorKey(for: .timeout, surface: .cloudService) == .cloudUnavailable)
        #expect(L10nKey.errorKey(for: .unavailable, surface: .cloudService) == .cloudUnavailable)
        #expect(L10nKey.errorKey(for: .hostOffline, surface: .cloudService) == .cloudUnavailable)
        #expect(L10nKey.errorKey(for: .revoked, surface: .cloudService) == .cloudSessionEnded)
        #expect(L10nKey.errorKey(for: .security, surface: .cloudService) == .cloudSessionEnded)
        #expect(L10nKey.errorKey(for: .conflict, surface: .cloudService) == .errorConflict)
        #expect(L10nKey.errorKey(for: .internalError, surface: .cloudService) == .errorInternal)
        #expect(
            L10nKey.errorKey(for: .authorizationExpired, surface: .cloudService)
                == .errorAuthorizationExpired
        )
        // The welcome keeps its own mapping: its `.unavailable` copy is pinned
        // by the committed cloud-welcome/sign-in-error golden.
        #expect(L10nKey.errorKey(for: .unavailable, surface: .cloudSignIn) == .errorUnavailable)
    }

    @Test("the Cloud welcome renders the Cloud-specific error mapping")
    func cloudWelcomeUsesCloudErrorMapping() throws {
        let root = try #require(
            URL(fileURLWithPath: #filePath)
                .deletingLastPathComponent()
                .deletingLastPathComponent()
                .appendingPathComponent("WhaleRein")
        )
        let source = try String(
            contentsOf: root.appendingPathComponent("Views/CloudSignInView.swift"),
            encoding: .utf8
        )
        #expect(
            source.contains("cloud.errorCode.map({ L10nKey.errorKey(for: $0, surface: .cloudSignIn) })"),
            "CloudWelcomeView must not fall back to Host/Standalone error copy"
        )
    }
}
