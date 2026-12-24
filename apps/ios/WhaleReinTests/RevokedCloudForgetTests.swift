// Regressions for the revoked-installation dead end: a globally revoked Cloud
// installation must clear its local pairing/revoked block with ForgetLocalDevice
// (keeping the Cloud account signed in), while Standalone still forgets the
// remote pairing.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Revoked installation forget routing")
@MainActor
struct RevokedInstallationForgetTests {
    private func makeRuntime(
        activeInstance: FixtureInstance,
        json: String
    ) throws -> (AppRuntime, URL) {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinRevokedForget-\(UUID().uuidString)", isDirectory: true)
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

    @Test("a revoked Cloud installation forgets locally and keeps the account signed in")
    func revokedCloudInstallationForgetsLocally() async throws {
        let (runtime, directory) = try makeRuntime(
            activeInstance: .cloudProduction,
            json: """
            {
              "host_id": "studio-mac",
              "active_session": "",
              "cloud_signed_in": true,
              "forget_device_failure": true,
              "sessions": []
            }
            """
        )
        defer { try? FileManager.default.removeItem(at: directory) }
        #expect(runtime.activeInstance?.isStandalone == false)

        await runtime.launchRestore()
        let account = try #require(
            runtime.cloudSignIn?.account,
            "fixture must seed a signed-in Cloud account"
        )
        runtime.enterRevoked()
        #expect(runtime.isRevoked)

        await runtime.forgetAfterRevocation()

        #expect(
            runtime.revocationForgetError == nil,
            "ForgetDevice conflicts for a revoked Cloud installation; ForgetLocalDevice must be used"
        )
        #expect(!runtime.isRevoked, "local forget must clear the revoked block")
        #expect(
            runtime.cloudSignIn?.account == account,
            "the Cloud account stays signed in after a local forget"
        )
        #expect(runtime.rootContent == .cloudSignIn, "the user returns to the Cloud directory root")
    }

    @Test("a revoked Standalone installation still forgets the remote pairing")
    func revokedStandaloneInstallationForgetsDevice() async throws {
        let (runtime, directory) = try makeRuntime(
            activeInstance: .standalone,
            json: """
            {
              "host_id": "studio-mac",
              "active_session": "",
              "sessions": []
            }
            """
        )
        defer { try? FileManager.default.removeItem(at: directory) }
        #expect(runtime.activeInstance?.isStandalone == true)

        await runtime.launchRestore()
        #expect(runtime.cloudSignIn == nil)
        runtime.enterRevoked()

        await runtime.forgetAfterRevocation()

        #expect(runtime.revocationForgetError == nil)
        #expect(!runtime.isRevoked)
        #expect(runtime.rootContent == .standalonePairing)
    }

    @Test("forgetting a revoked Cloud installation restores the retained account and clears the stale revocation")
    func revokedCloudForgetRestoresRetainedAccount() async throws {
        let (runtime, directory) = try makeRuntime(
            activeInstance: .cloudProduction,
            json: """
            {
              "host_id": "studio-mac",
              "active_session": "",
              "cloud_signed_in": true,
              "forget_device_failure": true,
              "sessions": []
            }
            """
        )
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.launchRestore()
        let account = try #require(runtime.cloudSignIn?.account)
        let cloud = try #require(runtime.cloudSignIn)

        // An authorization failure while connecting (or loading the directory)
        // ends the model's Cloud session and raises the revoked state. Core
        // then clears the local identity and revoked block on ForgetLocalDevice
        // while retaining the signed-in Cloud account.
        cloud.endAuthorizedSession()
        runtime.enterRevoked()
        #expect(cloud.account == nil)
        #expect(cloud.errorCode == .revoked)
        #expect(cloud.logoutPending)
        #expect(runtime.isRevoked)

        await runtime.forgetAfterRevocation()

        #expect(runtime.revocationForgetError == nil)
        #expect(!runtime.isRevoked)
        #expect(runtime.rootContent == .cloudSignIn)
        #expect(
            cloud.account == account,
            "Core keeps the Cloud account signed in after a local identity reset; Forget must restore it"
        )
        #expect(cloud.phase.isSignedIn)
        #expect(cloud.errorCode == nil, "the revoked error must not survive a successful Forget")
        #expect(!cloud.logoutPending, "the stale pending sign-out must not survive a local reset")
        #expect(cloud.isDirectoryFresh, "the directory must be reloaded from Core, not left stale")
        #expect(cloud.directory.hosts.map(\.hostId) == ["host-local"])
        #expect(cloud.isConnectingHostId == nil, "Forget must not retry the revoked connect")
        #expect(cloud.autoOpenedHostId == nil)
    }
}

@Suite("Revoked Cloud recovery model")
@MainActor
struct RevokedCloudRecoveryModelTests {
    @Test("resuming after a local reset replaces stale directory rows and does not auto-route")
    func resumeReplacesStaleDirectoryWithoutAutoRoute() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.connectGateEnabled = false
        fake.hosts = [CloudTestFixtures.host(id: "host-stale", access: "ready")]
        let cloud = CloudTestFixtures.model(fake)
        // The model is still signed in with a loaded directory when the Host
        // reports the revocation (observed through the shell access state).
        cloud.apply(.restored(account: CloudTestFixtures.account, logoutPending: false))
        cloud.apply(.directoryLoaded(fake.hosts))
        #expect(cloud.phase.isSignedIn)
        #expect(cloud.directory.hosts.map(\.hostId) == ["host-stale"])

        fake.hosts = [CloudTestFixtures.host(id: "host-fresh", access: "none")]
        await cloud.resumeAfterDeviceReset()

        #expect(cloud.account == CloudTestFixtures.account)
        #expect(cloud.phase.isSignedIn)
        #expect(cloud.errorCode == nil)
        #expect(!cloud.logoutPending)
        #expect(cloud.isDirectoryFresh)
        #expect(
            cloud.directory.hosts.map(\.hostId) == ["host-fresh"],
            "stale authorized rows must not outlive the local pairing"
        )
        #expect(fake.connectHostIds.isEmpty, "recovery must let the user choose, not retry the connect")
        #expect(cloud.isConnectingHostId == nil)
        #expect(cloud.autoOpenedHostId == nil)
    }

    @Test("resuming after a local reset clears a revoked session error and pending sign-out")
    func resumeClearsRevokedSessionPresentation() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        let cloud = CloudTestFixtures.model(fake)
        cloud.apply(.restored(account: CloudTestFixtures.account, logoutPending: false))
        cloud.apply(.directoryLoaded([]))
        cloud.endAuthorizedSession()
        #expect(cloud.account == nil)
        #expect(cloud.errorCode == .revoked)
        #expect(cloud.logoutPending)

        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "none")]
        await cloud.resumeAfterDeviceReset()

        #expect(cloud.account == CloudTestFixtures.account)
        #expect(cloud.errorCode == nil)
        #expect(!cloud.logoutPending)
        #expect(cloud.directory.hosts.map(\.hostId) == ["host-a"])
        #expect(fake.connectHostIds.isEmpty)
    }
}

@Suite("Revoked installation forget routing wiring")
struct RevokedInstallationForgetWiringTests {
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

    @Test("the revoked root forgets locally for Cloud and remotely for Standalone")
    func revokedRootForgetRouting() throws {
        let shell = try source("App/AppRuntime+Shell.swift")
        let start = try #require(shell.range(of: "func forgetAfterRevocation() async"))
        let end = try #require(
            shell.range(of: "func setReasoningVisible", range: start.upperBound..<shell.endIndex),
            "expected the next runtime action after forgetAfterRevocation"
        )
        let body = String(shell[start.lowerBound..<end.lowerBound])
        let gate = try #require(
            body.range(of: "activeInstance?.isStandalone == true"),
            "forget routing must branch on the active instance kind"
        )
        let remote = try #require(
            body.range(of: "try await bridge.forgetDevice()"),
            "Standalone must keep the remote forget"
        )
        let local = try #require(
            body.range(of: "try await bridge.forgetLocalDevice()"),
            "Cloud must use the local forget"
        )
        #expect(
            gate.lowerBound < remote.lowerBound && remote.lowerBound < local.lowerBound,
            "Cloud (non-Standalone) is the else branch that calls forgetLocalDevice"
        )
        let resume = try #require(
            body.range(of: "resumeAfterDeviceReset()"),
            "Cloud Forget must restore the retained account from Core after the local reset"
        )
        let cloudOnly = try #require(
            body.range(of: "if !isStandalone"),
            "the account restore must be Cloud-only"
        )
        #expect(
            local.upperBound < cloudOnly.lowerBound && cloudOnly.lowerBound < resume.lowerBound,
            "the Cloud branch restores the account after the local forget"
        )

        let model = try source("Presentation/CloudSignInModel.swift")
        #expect(model.contains("func resumeAfterDeviceReset() async"))
        #expect(model.contains("func restore(allowAutoRoute: Bool = true) async"))
        #expect(model.contains("await restore(allowAutoRoute: false)"))

        let view = try source("Views/RootChromeViews.swift")
        #expect(
            view.contains("app.forgetAfterRevocation()"),
            "the revoked screen must keep using the runtime's routed forget action"
        )
        #expect(
            !view.contains("forgetDevice()") && !view.contains("forgetLocalDevice()"),
            "views must not choose the forget primitive directly"
        )
    }
}
