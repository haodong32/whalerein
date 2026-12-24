// Regressions for cold-start Cloud landing, session loss and sign-in sheet
// presentation.
//
// Core owns the attempt, the verified account, the landing rule, directory
// freshness and the account reset on an authorization failure. These tests pin
// the thin presentation that remains: the ASWebAuthenticationSession glue, the
// one-shot landing action and the sign-out/error surface.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Cloud restore and revocation regressions")
@MainActor
struct CloudRestoreAndRevocationTests {
    @Test("cold launch selects Core's active Host from the landing projection")
    func launchRestoreUsesCoreActiveHost() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        runtime.cloudSignIn = CloudTestFixtures.model(fake)
        runtime.didBootstrap = true

        await runtime.launchRestore()

        let bridge = try #require(runtime.bridge)
        let activeHost = try #require(bridge.shell?.landing.pairedActiveHostId)
        #expect(bridge.shell?.hosts.contains(where: { $0.hostId == activeHost }) == true)
        #expect(runtime.selectedHostId == activeHost)
        #expect(bridge.selectedHostId == activeHost)
        #expect(bridge.shell?.activeHost == activeHost)
    }

    @Test("a shell-seeded Cloud restore auto-opens the sole authorized computer")
    func shellSeedRestoreKeepsAutoOpenedHost() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "auto-host", access: "ready")]
        fake.directoryFresh = true
        let cloud = CloudTestFixtures.model(fake)

        await cloud.applyShellRestore(allowAutoRoute: true)

        #expect(cloud.autoOpenedHostId == "auto-host")
        #expect(cloud.account?.accountId == CloudTestFixtures.account.accountId)
        #expect(cloud.directory.hosts.map(\.hostId) == ["auto-host"])
        #expect(cloud.environment == "production")
    }

    @Test("cold launch without an auto-route uses the paired shell fallback")
    func launchRestoreUsesShellFallbackWithoutAutoRoute() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        runtime.cloudSignIn = CloudTestFixtures.model(fake)
        runtime.didBootstrap = true

        await runtime.launchRestore()

        let shellHost = try #require(runtime.bridge?.shell?.hosts.first?.hostId)
        #expect(runtime.selectedHostId == shellHost)
        #expect(runtime.bridge?.selectedHostId == shellHost)
    }

    @Test("a directory authorization failure ends the signed-in Cloud session in Core")
    func directoryAuthorizationFailureSignsOut() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "ready")]
        let cloud = CloudTestFixtures.model(fake)
        var signedOut = 0
        cloud.onSignedOut = { signedOut += 1 }
        await cloud.restore(allowAutoRoute: false)
        #expect(cloud.phase.isSignedIn)

        fake.hostsError = SessionServiceError(.security)
        await cloud.refreshDirectory()

        #expect(cloud.phase == .signedOut)
        #expect(cloud.account == nil)
        #expect(signedOut == 1, "Core's reset is surfaced once")
        #expect(
            cloud.errorCode == nil,
            "the shell never classifies the failure; Core already reset the account"
        )
        #expect(cloud.directory == .idle)
    }

    @Test("a connection authorization failure ends the signed-in Cloud session in Core")
    func connectionAuthorizationFailureSignsOut() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.landingOverride = .showPicker
        fake.connectGateEnabled = false
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        let cloud = CloudTestFixtures.model(fake)
        var signedOut = 0
        cloud.onSignedOut = { signedOut += 1 }
        await cloud.restore(allowAutoRoute: false)
        let eligible = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })

        fake.connectError = SessionServiceError(.security)
        await cloud.connect(eligible)

        #expect(cloud.phase == .signedOut)
        #expect(cloud.account == nil)
        #expect(signedOut == 1)
        #expect(cloud.errorCode == nil)
    }

    @Test("authorized auto-route opens the sole online host")
    func authorizedAutoRouteOpensHost() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "ready")]
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.restore()

        #expect(opened == ["host-a"])
    }

    @Test("a revoked restored session is verified before any Host auto-opens")
    func revokedRestoreDoesNotAutoOpenHost() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "ready")]
        // Core answers a lost session with a signed-out projection and the
        // shell reports the security failure.
        fake.refreshError = SessionServiceError(.security)
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        var signedOut = 0
        cloud.onOpenHost = { opened.append($0) }
        cloud.onSignedOut = { signedOut += 1 }

        await cloud.restore()

        #expect(cloud.phase == .signedOut)
        #expect(cloud.account == nil)
        #expect(signedOut == 1)
        #expect(
            opened.isEmpty,
            "A retained session that Cloud reports revoked must not auto-open its computer"
        )
        #expect(cloud.autoOpenedHostId == nil)
    }

    @Test("an offline verification failure keeps the restored session and auto-opens its Host")
    func offlineVerificationKeepsRestoredSession() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "ready")]
        fake.refreshError = SessionServiceError(.unavailable)
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.restore()

        #expect(cloud.account == CloudTestFixtures.account)
        #expect(opened == ["host-a"])
    }

    @Test("auto-connect records and opens the sole eligible online host")
    func autoConnectRecordsAndOpensHost() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "none")]
        fake.connectGateEnabled = false
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.restore()

        #expect(opened == ["host-a"])
        #expect(cloud.autoOpenedHostId == "host-a")
        #expect(cloud.isConnectingHostId == nil)
        #expect(fake.connectHostIds == ["host-a"])
    }

    @Test("showAllHosts cancels an in-flight auto-connect before it can open a host")
    func showAllHostsCancelsAutoConnect() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "none")]
        fake.connectGateEnabled = true
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        let restore = Task { await cloud.restore() }
        await fake.waitForConnectStart()
        #expect(cloud.isConnectingHostId == "host-a")

        cloud.showAllHosts()
        fake.releaseConnect()
        await restore.value

        #expect(opened.isEmpty)
        #expect(cloud.isConnectingHostId == nil)
        #expect(cloud.autoConnectingHostName == nil)
        #expect(cloud.account != nil)
    }

    @Test("a stale eligible row cannot start a connect for a removed host")
    func staleEligibleConnectIsIgnored() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.landingOverride = .showPicker
        fake.connectGateEnabled = false
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore(allowAutoRoute: false)
        let stale = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })

        // A newer projection no longer contains the row.
        fake.hosts = [CloudTestFixtures.host(id: "host-b", access: "ready")]
        cloud.applyShellDirectory()

        await cloud.connect(stale)

        #expect(
            fake.connectHostIds.isEmpty,
            "a row absent from Core's projected directory must never start a connect"
        )
        #expect(cloud.errorCode == nil)
    }

    @Test("a stale authorized row cannot open a host removed from the directory")
    func staleHostOpenIsIgnored() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.landingOverride = .showPicker
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "ready"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore(allowAutoRoute: false)
        let stale = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })

        fake.hosts = [CloudTestFixtures.host(id: "host-b", access: "ready")]
        cloud.applyShellDirectory()
        cloud.openHost(stale)

        #expect(opened.isEmpty)
        #expect(cloud.autoOpenedHostId == nil)
    }

    @Test("a first directory failure owns one unavailable surface, not a banner")
    func firstDirectoryFailureShowsOnlyUnavailable() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore(allowAutoRoute: false)
        #expect(cloud.directory == .empty)

        fake.hostsError = SessionServiceError(.timeout)
        await cloud.refreshDirectory()

        #expect(cloud.directory == .unavailable(.timeout))
        #expect(
            cloud.errorCode == nil,
            "the unavailable surface carries the message; the banner is for retained rows"
        )
        #expect(cloud.directoryErrorKey == nil)
        #expect(!cloud.isDirectoryFresh)

        // A successful read restores the empty surface and clears the failure.
        fake.hostsError = nil
        await cloud.refreshDirectory()
        #expect(cloud.directory == .empty)
        #expect(cloud.isDirectoryFresh)
    }

    @Test("a failed directory refresh blocks Host actions while retaining rows")
    func failedDirectoryRefreshBlocksHostActions() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.landingOverride = .showPicker
        fake.connectGateEnabled = false
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "ready"),
            CloudTestFixtures.host(id: "host-b", access: "none"),
        ]
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore(allowAutoRoute: false)
        #expect(cloud.isDirectoryFresh)
        let authorized = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })
        let eligible = try #require(cloud.directory.hosts.first { $0.hostId == "host-b" })

        fake.hostsError = SessionServiceError(.timeout)
        await cloud.refreshDirectory()

        #expect(!cloud.isDirectoryFresh)
        #expect(cloud.directory.hosts.count == 2, "rows stay visible for context")
        #expect(cloud.directoryErrorKey == L10nKey.errorKey(for: .timeout))

        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        cloud.openHost(authorized)
        await cloud.connect(eligible)
        #expect(opened.isEmpty)
        #expect(fake.connectHostIds.isEmpty)
    }

    @Test("a revoked sign-out failure keeps the account signed in")
    func revokedSignOutFailureKeepsAccount() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        let cloud = CloudTestFixtures.model(fake)

        await cloud.restore()
        #expect(cloud.phase.isSignedIn)

        // Core keeps the account for a Host/device grant refusal; the shell
        // surfaces the failure instead of signing out on its own.
        fake.signOutError = SessionServiceError(.revoked)
        await cloud.signOut()

        #expect(cloud.phase.isSignedIn)
        #expect(cloud.signOutErrorCode == .revoked)
    }

    @Test("a transient sign-out failure is surfaced and in-flight state is visible")
    func signOutFailureAndProgressAreVisible() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        let cloud = CloudTestFixtures.model(fake)

        await cloud.restore()
        #expect(cloud.phase.isSignedIn)
        fake.signOutError = SessionServiceError(.timeout)
        await cloud.signOut()

        #expect(cloud.phase.isSignedIn)
        #expect(cloud.signOutErrorCode == .timeout)
        #expect(
            cloud.signOutErrorKey == .cloudUnavailable,
            "a Cloud sign-out timeout must not blame a Host"
        )
        #expect(!cloud.isSigningOut)

        // A service-unavailable sign-out failure is also Cloud reachability,
        // not the generic "feature is not available yet" copy.
        fake.signOutError = SessionServiceError(.unavailable)
        await cloud.signOut()
        #expect(cloud.phase.isSignedIn)
        #expect(cloud.signOutErrorCode == .unavailable)
        #expect(cloud.signOutErrorKey == .cloudUnavailable)

        fake.signOutError = nil
        fake.signOutGateEnabled = true
        let task = Task { await cloud.signOut() }
        // Requests: timeout, unavailable, then this gated attempt.
        await fake.waitForSignOutStart(count: 3)
        #expect(cloud.isSigningOut)
        #expect(cloud.signOutErrorCode == nil)

        fake.releaseSignOut()
        await task.value

        #expect(!cloud.isSigningOut)
        #expect(!cloud.phase.isSignedIn)
        #expect(cloud.signOutErrorCode == nil)
    }

    @Test("a completed sign-out clears the presentation and reports the pending projection")
    func completedSignOutClearsPresentation() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "ready")]
        fake.signOutResult = false
        let cloud = CloudTestFixtures.model(fake)
        var signedOut = 0
        cloud.onSignedOut = { signedOut += 1 }

        await cloud.restore(allowAutoRoute: false)
        await cloud.signOut()

        #expect(cloud.phase == .signedOut)
        #expect(cloud.account == nil)
        #expect(cloud.logoutPending, "Core could not confirm the remote sign-out")
        #expect(signedOut == 1)
        #expect(cloud.autoOpenedHostId == nil)
    }

    // MARK: - Sign-in sheet glue

    @Test("signing in dispatches one Core attempt and opens the system sheet")
    func signInDispatchesOneAttempt() async throws {
        let fake = FakeCloudAccountService()
        fake.authStartResult = CloudAuthAttempt(
            url: URL(string: "https://login.example.test/authorize?state=abc")!,
            attemptId: "attempt-1"
        )
        let authenticator = FakeCloudAuthenticator()
        let cloud = CloudTestFixtures.model(fake, authenticator: authenticator)

        await cloud.signIn()

        #expect(fake.authStartRequestCount == 1)
        #expect(authenticator.completion != nil)
        #expect(cloud.phase == .authorizing)
        #expect(cloud.isAuthPresented)
        #expect(cloud.isBusy)
    }

    @Test("a callback with a mismatched OAuth state is forwarded and Core rejects it")
    func mismatchedCallbackStateIsRejectedByCore() async throws {
        let fake = FakeCloudAccountService()
        fake.authStartResult = CloudAuthAttempt(
            url: URL(string: "https://login.example.test/authorize?state=expected")!,
            attemptId: "attempt-1"
        )
        // Core is the only OAuth state validator: it rejects the exchange.
        fake.authCompleteError = SessionServiceError(.security)
        let authenticator = FakeCloudAuthenticator()
        let cloud = CloudTestFixtures.model(fake, authenticator: authenticator)

        await cloud.signIn()
        let callback = try #require(URL(string: "whalerein://auth/callback?code=x&state=other"))
        authenticator.finish(callbackURL: callback)
        await waitUntil { !cloud.isBusy }

        #expect(
            fake.authCompleteRequestCount == 1,
            "the shell forwards the callback instead of pre-validating its state"
        )
        #expect(cloud.errorCode == .security)
        #expect(cloud.phase == .signedOut)
    }

    @Test("a callback retires the system sheet before the exchange settles")
    func callbackRetiresSystemAuthentication() async throws {
        let fake = FakeCloudAccountService()
        fake.authStartResult = CloudAuthAttempt(
            url: URL(string: "https://login.example.test/authorize?state=abc")!,
            attemptId: "attempt-1"
        )
        fake.authCompleteResult = CloudTestFixtures.account
        let authenticator = FakeCloudAuthenticator()
        let cloud = CloudTestFixtures.model(fake, authenticator: authenticator)

        await cloud.signIn()
        let callback = try #require(URL(string: "whalerein://auth/callback?code=x&state=abc"))
        await cloud.receiveCallback(callback)

        #expect(!cloud.isAuthPresented)
        #expect(authenticator.cancelCount == 1)
        #expect(fake.authCompleteRequestCount == 1)
        #expect(cloud.phase.isSignedIn)
    }

    @Test("cancelling while auth start is pending cannot present a stale sheet")
    func cancelDuringAuthStartStaysCancelled() async throws {
        let fake = FakeCloudAccountService()
        fake.authStartGateEnabled = true
        let authenticator = FakeCloudAuthenticator()
        let cloud = CloudTestFixtures.model(fake, authenticator: authenticator)

        let signIn = Task { await cloud.signIn() }
        await fake.waitForAuthStart()
        await cloud.cancelSignIn()
        fake.releaseAuthStart(
            result: CloudAuthAttempt(
                url: URL(string: "https://login.example.test/authorize?state=abc")!,
                attemptId: "attempt-1"
            )
        )
        await signIn.value

        #expect(cloud.phase == .signedOut)
        #expect(!cloud.isAuthPresented)
        #expect(cloud.wasCancelled)
        #expect(authenticator.completion == nil, "a cancelled attempt never opens the sheet")
        #expect(fake.authCancelCount > 0)
    }

    @Test("sign-out during an in-flight connect does not open a host")
    func signOutDuringConnectDoesNotOpenHost() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.landingOverride = .showPicker
        fake.connectGateEnabled = true
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore(allowAutoRoute: false)
        let eligible = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })

        let connect = Task { await cloud.connect(eligible) }
        await fake.waitForConnectStart()
        await cloud.signOut()
        fake.releaseConnect(hostId: "host-a")
        await connect.value

        #expect(opened.isEmpty)
    }

    private func waitUntil(
        _ condition: @MainActor () -> Bool,
        attempts: Int = 100
    ) async {
        for _ in 0..<attempts {
            if condition() { return }
            await Task.yield()
            try? await Task.sleep(for: .milliseconds(10))
        }
    }
}

@Suite("Cloud sign-in dispatch over the Core bridge")
@MainActor
struct CloudInstanceSignInBridgeTests {
    @Test("the bridge dispatches the payload-free sign-in and Core resolves the environment")
    func bridgeDispatchesTheInstanceSignIn() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")

        let attempt = try await bridge.cloudAuthStart()

        #expect(!attempt.attemptId.isEmpty)
        #expect(bridge.shell?.cloud.environment == "production")
        #expect(bridge.shell?.cloud.platform == "ios")
        // A scenario keeps its seeded account; a real signed-out instance
        // projects `starting` while the attempt is open.
        #expect(bridge.shell?.cloud.authAttempt?.attemptId == attempt.attemptId)
        #expect(bridge.cloudProjection.environment == "production")
        #expect(bridge.cloudProjection.account != nil)
    }
}
