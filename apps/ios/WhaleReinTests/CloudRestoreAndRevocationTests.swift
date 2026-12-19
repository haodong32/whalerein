// Regressions for cold-start Cloud auto-open precedence, post-await route
// fencing, and clearing Cloud sign-in presentation after current-session
// revocation.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Cloud restore and revocation regressions")
@MainActor
struct CloudRestoreAndRevocationTests {
    @Test("launch host selection prefers the auto-opened host")
    func launchHostSelectionPrefersAutoOpenedHost() {
        let selected = AppRuntime.launchHostSelection(
            autoOpenedHostId: "auto-host",
            lastSessionHostId: "last-session-host",
            defaultHostId: "default-host",
            onlineHostIds: ["online-host"],
            firstHostId: "first-host"
        )
        #expect(selected == "auto-host")
    }

    @Test("launch host selection keeps the shell fallback order without auto-open")
    func launchHostSelectionFallsBackInOrder() {
        #expect(
            AppRuntime.launchHostSelection(
                autoOpenedHostId: nil,
                lastSessionHostId: "last-session-host",
                defaultHostId: "default-host",
                onlineHostIds: ["online-host"],
                firstHostId: "first-host"
            ) == "last-session-host"
        )
        #expect(
            AppRuntime.launchHostSelection(
                autoOpenedHostId: nil,
                lastSessionHostId: nil,
                defaultHostId: "default-host",
                onlineHostIds: ["online-host"],
                firstHostId: "first-host"
            ) == "default-host"
        )
        #expect(
            AppRuntime.launchHostSelection(
                autoOpenedHostId: nil,
                lastSessionHostId: nil,
                defaultHostId: nil,
                onlineHostIds: ["online-host"],
                firstHostId: "first-host"
            ) == "online-host"
        )
        #expect(
            AppRuntime.launchHostSelection(
                autoOpenedHostId: nil,
                lastSessionHostId: nil,
                defaultHostId: nil,
                onlineHostIds: [],
                firstHostId: "first-host"
            ) == "first-host"
        )
        #expect(
            AppRuntime.launchHostSelection(
                autoOpenedHostId: nil,
                lastSessionHostId: nil,
                defaultHostId: nil,
                onlineHostIds: [],
                firstHostId: nil
            ) == nil
        )
        #expect(
            AppRuntime.launchHostSelection(
                autoOpenedHostId: "",
                lastSessionHostId: "last-session-host",
                defaultHostId: nil,
                onlineHostIds: [],
                firstHostId: nil
            ) == "last-session-host"
        )
    }

    @Test("cold launch keeps the host auto-opened during Cloud restore")
    func launchRestoreKeepsAutoOpenedHost() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "auto-host", access: "ready")]
        let cloud = CloudTestFixtures.model(fake)
        runtime.cloudSignIn = cloud
        // Keep bootstrap from re-running; this test isolates launchRestore's
        // own selection precedence against the paired shell fallback.
        runtime.didBootstrap = true

        await runtime.launchRestore()

        #expect(runtime.selectedHostId == "auto-host")
        #expect(runtime.bridge?.selectedHostId == "auto-host")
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

    @Test("current-session revocation clears Cloud sign-in presentation")
    func currentSessionRevocationClearsCloudSignIn() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        let cloud = CloudTestFixtures.model(fake)
        runtime.cloudSignIn = cloud
        runtime.installCallbacks()
        await cloud.restore()
        #expect(cloud.account != nil)

        let settings = try #require(runtime.accountSettings)
        settings.onSignedOut?(true)

        #expect(cloud.account == nil)
        #expect(cloud.phase == .signedOut)
        #expect(cloud.logoutPending)
        #expect(runtime.isPaired == false)
        #expect(runtime.conversation == nil)
    }

    @Test("current-session revocation passes through a confirmed sign-out state")
    func currentSessionRevocationConfirmedSignOut() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        let cloud = CloudTestFixtures.model(fake)
        runtime.cloudSignIn = cloud
        runtime.installCallbacks()
        await cloud.restore()

        let settings = try #require(runtime.accountSettings)
        settings.onSignedOut?(false)

        #expect(cloud.account == nil)
        #expect(cloud.logoutPending == false)
        #expect(runtime.isPaired == false)
    }

    @Test("an older directory refresh failure cannot overwrite a newer success")
    func olderDirectoryFailureDoesNotOverwriteNewerSuccess() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-old")]
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()
        #expect(cloud.directory.hosts.map(\.hostId) == ["host-old"])

        fake.hostsGateEnabled = true
        let older = Task { await cloud.refreshDirectory() }
        await fake.waitForHostsRequest(2)
        let newer = Task { await cloud.refreshDirectory() }
        await fake.waitForHostsRequest(3)

        fake.releaseHosts(1, with: .success([CloudTestFixtures.host(id: "host-new")]))
        await newer.value
        #expect(cloud.directory.hosts.map(\.hostId) == ["host-new"])

        fake.releaseHosts(0, with: .failure(SessionServiceError(.hostOffline)))
        await older.value
        #expect(
            cloud.directory.hosts.map(\.hostId) == ["host-new"],
            "a stale refresh result must not replace the newer directory"
        )
    }

    @Test("a directory authorization failure ends the signed-in Cloud session")
    func directoryAuthorizationFailureSignsOut() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        let cloud = CloudTestFixtures.model(fake)
        var signedOut = false
        cloud.onSignedOut = { signedOut = true }
        await cloud.restore()
        #expect(cloud.account != nil)

        fake.hostsError = SessionServiceError(.security)
        await cloud.refreshDirectory()

        #expect(cloud.phase == .signedOut)
        #expect(cloud.directory == .idle)
        #expect(signedOut, "an expired or revoked Cloud session must leave the signed-in UI")
    }

    @Test("a connection authorization failure ends the signed-in Cloud session")
    func connectionAuthorizationFailureSignsOut() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "none")]
        fake.connectGateEnabled = false
        let cloud = CloudTestFixtures.model(fake)
        var signedOut = false
        cloud.onSignedOut = { signedOut = true }
        await cloud.restore()
        let host = try #require(cloud.directory.hosts.first)

        fake.connectError = SessionServiceError(.security)
        await cloud.connect(host)

        #expect(cloud.phase == .signedOut)
        #expect(cloud.directory == .idle)
        #expect(signedOut, "an authorization failure while connecting must end the session")
    }

    @Test("an older connect cannot replace a newer explicit host open")
    func explicitHostOpenWinsOverOlderConnect() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()
        let eligible = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })
        let authorized = try #require(cloud.directory.hosts.first { $0.hostId == "host-b" })

        let connect = Task { await cloud.connect(eligible) }
        await fake.waitForConnectStart()
        cloud.openHost(authorized)
        fake.releaseConnect(hostId: "host-a")
        await connect.value

        #expect(opened == ["host-b"], "the later explicit open must win over the older connect")
    }

    @Test("a host removed from the directory cannot be opened from a stale row")
    func staleHostOpenIsIgnored() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "ready"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()
        let stale = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })

        fake.hosts = [CloudTestFixtures.host(id: "host-b", access: "ready")]
        await cloud.refreshDirectory()
        cloud.openHost(stale)

        #expect(opened.isEmpty)
    }

    @Test("a stale eligible row cannot start a connect for a removed host")
    func staleEligibleConnectIsIgnored() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        fake.connectGateEnabled = false
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()
        let stale = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })

        fake.hosts = [CloudTestFixtures.host(id: "host-b", access: "ready")]
        await cloud.refreshDirectory()
        await cloud.connect(stale)

        #expect(fake.connectHostIds.isEmpty)
        #expect(opened.isEmpty)
    }

    @Test("a connect stays busy until its post-connect directory refresh settles")
    func connectStaysBusyUntilDirectoryRefresh() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()
        let eligible = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })
        fake.hostsGateEnabled = true

        let connect = Task { await cloud.connect(eligible) }
        await fake.waitForConnectStart()
        fake.releaseConnect(hostId: "host-a")
        await fake.waitForHostsRequest(2)

        #expect(
            cloud.isConnectingHostId == "host-a",
            "the connect action must not re-enable rows while its directory refresh is still pending"
        )

        fake.releaseHosts(0, with: .success(fake.hosts))
        await connect.value
        #expect(cloud.isConnectingHostId == nil)
    }

    @Test("a Host removed while connecting is not opened or kept busy")
    func removedHostDuringConnectIsNotOpened() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        fake.connectGateEnabled = true
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()
        let eligible = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })

        let connect = Task { await cloud.connect(eligible) }
        await fake.waitForConnectStart()
        fake.hosts = [CloudTestFixtures.host(id: "host-b", access: "ready")]
        fake.releaseConnect(hostId: "host-a")
        await connect.value

        #expect(opened.isEmpty, "a removed Host must not be opened after connect")
        #expect(cloud.isConnectingHostId == nil)
    }

    @Test("a failed directory refresh blocks Host open and connect while retaining rows")
    func failedDirectoryRefreshBlocksHostActions() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        fake.connectGateEnabled = false
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()
        let eligible = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })
        let authorized = try #require(cloud.directory.hosts.first { $0.hostId == "host-b" })

        fake.hostsError = SessionServiceError(.hostOffline)
        await cloud.refreshDirectory()

        #expect(cloud.directory.hosts.map(\.hostId) == ["host-a", "host-b"])
        #expect(!cloud.isRefreshingDirectory)
        cloud.openHost(authorized)
        await cloud.connect(eligible)

        #expect(opened.isEmpty)
        #expect(fake.connectHostIds.isEmpty)
    }

    @Test("a failed post-connect directory refresh prevents opening the Host")
    func failedPostConnectRefreshDoesNotOpenHost() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        fake.connectGateEnabled = true
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()
        let eligible = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })

        let connect = Task { await cloud.connect(eligible) }
        await fake.waitForConnectStart()
        fake.hostsError = SessionServiceError(.hostOffline)
        fake.releaseConnect(hostId: "host-a")
        await connect.value

        #expect(opened.isEmpty)
        #expect(cloud.isConnectingHostId == nil)
        #expect(cloud.directory.hosts.map(\.hostId) == ["host-a", "host-b"])
    }

    @Test("a connect opens only the Host Core confirmed")
    func connectOpensOnlyConfirmedHost() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        fake.connectGateEnabled = false
        let service = ConfirmedHostOverrideService(base: fake)
        service.confirmedHostId = "host-b"
        let cloud = CloudSignInModel(
            service: service,
            fence: CloudSignInFence(instanceId: "instance-1", activationGeneration: 0),
            fenceIsCurrent: { true }
        )
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()
        let eligible = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })

        await cloud.connect(eligible)

        #expect(fake.connectHostIds == ["host-a"])
        #expect(opened.isEmpty)
        #expect(cloud.isConnectingHostId == nil)
        #expect(cloud.directory.hosts.map(\.hostId) == ["host-a", "host-b"])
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
        fake.refreshError = SessionServiceError(.revoked)
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.restore()

        #expect(cloud.phase == .signedOut)
        #expect(cloud.account == nil)
        #expect(
            opened.isEmpty,
            "A retained session that Cloud reports revoked must not auto-open its computer"
        )
        #expect(cloud.autoOpenedHostId == nil)
    }

    @Test("a revoked status read during restore signs out locally")
    func revokedStatusDuringRestoreSignsOut() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.statusError = SessionServiceError(.revoked)
        let cloud = CloudTestFixtures.model(fake)
        var signedOut = 0
        cloud.onSignedOut = { signedOut += 1 }

        await cloud.restore()

        #expect(cloud.phase == .signedOut)
        #expect(cloud.logoutPending)
        #expect(cloud.errorCode == .revoked)
        #expect(signedOut == 1)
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

    @Test("a failed sign-out during auto-connect clears the connecting presentation")
    func failedSignOutDuringAutoConnectClearsProgress() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "none")]
        fake.connectGateEnabled = true
        fake.signOutError = SessionServiceError(.unavailable)
        let cloud = CloudTestFixtures.model(fake)

        let restore = Task { await cloud.restore() }
        await fake.waitForConnectStart()
        #expect(cloud.autoConnectingHostName != nil)

        await cloud.signOut()

        #expect(cloud.autoConnectingHostName == nil)
        fake.releaseConnect()
        await restore.value
    }

    @Test("a revoked sign-out failure leaves the signed-in UI")
    func revokedSignOutFailureLeavesSignedInUI() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        let cloud = CloudTestFixtures.model(fake)

        await cloud.restore()
        #expect(cloud.phase.isSignedIn)
        fake.signOutError = SessionServiceError(.revoked)
        await cloud.signOut()

        #expect(!cloud.phase.isSignedIn)
        #expect(cloud.logoutPending)
        #expect(cloud.errorCode == .revoked)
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
        #expect(cloud.signOutErrorKey == L10nKey.errorKey(for: .timeout))
        #expect(!cloud.isSigningOut)

        fake.signOutError = nil
        fake.signOutGateEnabled = true
        let task = Task { await cloud.signOut() }
        await fake.waitForSignOutStart(count: 2)
        #expect(cloud.isSigningOut)
        #expect(cloud.signOutErrorCode == nil)

        fake.releaseSignOut()
        await task.value

        #expect(!cloud.isSigningOut)
        #expect(!cloud.phase.isSignedIn)
        #expect(cloud.signOutErrorCode == nil)
    }

    @Test("a superseded auto-connect cannot clear a newer connecting presentation")
    func staleAutoConnectDoesNotClearNewerProgress() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "none")]
        fake.connectGateEnabled = true
        let cloud = CloudTestFixtures.model(fake)

        let first = Task { await cloud.restore() }
        await fake.waitForConnectStart()
        #expect(cloud.autoConnectingHostName == "Computer host-a")

        cloud.markSignedOutLocally(pending: false)
        fake.hosts = [CloudTestFixtures.host(id: "host-b", access: "none")]
        let second = Task { await cloud.restore() }
        await fake.waitForConnectStart(count: 2)
        #expect(cloud.autoConnectingHostName == "Computer host-b")

        fake.releaseConnect(hostId: "host-a")
        await first.value
        #expect(cloud.autoConnectingHostName == "Computer host-b")

        fake.releaseConnect(hostId: "host-b")
        await second.value
        #expect(cloud.autoConnectingHostName == nil)
    }

    @Test("a stale verify failure cannot revoke after a clean local sign-out")
    func staleVerifyFailureCannotRevokeCleanSignOut() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.refreshError = SessionServiceError(.revoked)
        fake.refreshGateEnabled = true
        let cloud = CloudTestFixtures.model(fake)
        var signedOut = 0
        cloud.onSignedOut = { signedOut += 1 }

        let restore = Task { await cloud.restore() }
        await fake.waitForRefreshStart()
        #expect(cloud.account != nil)

        cloud.markSignedOutLocally(pending: false)
        fake.releaseRefresh()
        await restore.value

        #expect(cloud.phase == .signedOut)
        #expect(cloud.errorCode == nil)
        #expect(cloud.logoutPending == false)
        #expect(signedOut == 0)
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
                url: URL(string: "https://example.com/auth")!,
                attemptId: "attempt-1"
            )
        )
        await signIn.value

        #expect(cloud.phase == .signedOut)
        #expect(!cloud.isAuthPresented)
        #expect(authenticator.completion == nil)
        #expect(fake.authCancelCount >= 1)
    }

    @Test("a URL callback retires the system sheet before it can undo sign-in")
    func callbackRetiresSystemAuthentication() async throws {
        let fake = FakeCloudAccountService()
        fake.authStartResult = CloudAuthAttempt(
            url: URL(string: "https://example.com/auth?state=state-attempt-1")!,
            attemptId: "attempt-1"
        )
        fake.authCompleteResult = CloudTestFixtures.account
        let authenticator = FakeCloudAuthenticator()
        let cloud = CloudTestFixtures.model(fake, authenticator: authenticator)

        await cloud.signIn()
        #expect(cloud.phase == .authorizing)
        await cloud.receiveCallback(
            URL(string: "whalerein://auth/callback?code=ok&state=state-attempt-1")!
        )

        #expect(cloud.phase == .signedIn(CloudTestFixtures.account))
        #expect(!cloud.isAuthPresented)
        #expect(authenticator.cancelCount == 1)
        #expect(fake.authCompleteRequestCount == 1)

        authenticator.finish(error: NSError(domain: "test", code: 1))
        try await Task.sleep(for: .milliseconds(20))

        #expect(cloud.phase == .signedIn(CloudTestFixtures.account))
        #expect(fake.authCancelCount == 0)
    }

    @Test("a callback for a different auth attempt cannot complete the current one")
    func staleCallbackStateIsIgnored() async throws {
        let fake = FakeCloudAccountService()
        fake.authStartResult = CloudAuthAttempt(
            url: URL(string: "https://example.com/auth?state=state-attempt-current")!,
            attemptId: "attempt-current"
        )
        fake.authCompleteResult = CloudTestFixtures.account
        let authenticator = FakeCloudAuthenticator()
        let cloud = CloudTestFixtures.model(fake, authenticator: authenticator)

        await cloud.signIn()
        await cloud.receiveCallback(
            URL(string: "whalerein://auth/callback?code=stale&state=state-attempt-old")!
        )

        #expect(cloud.phase == .authorizing)
        #expect(fake.authCompleteRequestCount == 0)
    }

    @Test("a system callback with the wrong auth state fails instead of hanging")
    func mismatchedSystemCallbackFails() async throws {
        let fake = FakeCloudAccountService()
        fake.authStartResult = CloudAuthAttempt(
            url: URL(string: "https://example.com/auth?state=state-attempt-current")!,
            attemptId: "attempt-current"
        )
        let authenticator = FakeCloudAuthenticator()
        let cloud = CloudTestFixtures.model(fake, authenticator: authenticator)

        await cloud.signIn()
        authenticator.finish(
            callbackURL: URL(
                string: "whalerein://auth/callback?code=old&state=state-attempt-old"
            )!
        )
        try await Task.sleep(for: .milliseconds(20))

        #expect(cloud.phase == .signedOut)
        #expect(!cloud.isBusy)
        #expect(fake.authCancelCount == 1)
        #expect(fake.authCompleteRequestCount == 0)
    }

    @Test("an authorization URL without OAuth state fails instead of hanging")
    func authorizationURLWithoutStateFails() async throws {
        let fake = FakeCloudAccountService()
        fake.authStartResult = CloudAuthAttempt(
            url: URL(string: "https://example.com/auth")!,
            attemptId: "attempt-no-state"
        )
        let authenticator = FakeCloudAuthenticator()
        let cloud = CloudTestFixtures.model(fake, authenticator: authenticator)

        await cloud.signIn()

        #expect(cloud.phase == .signedOut)
        #expect(!cloud.isBusy)
        #expect(fake.authCancelCount == 1)
        #expect(authenticator.completion == nil)
    }

    @Test("a late completion from a cancelled attempt cannot fail the next attempt")
    func staleAuthenticationCompletionCannotFailNextAttempt() async throws {
        let fake = FakeCloudAccountService()
        fake.authStartResult = CloudAuthAttempt(
            url: URL(string: "https://example.com/auth?state=state-attempt-1")!,
            attemptId: "attempt-1"
        )
        let authenticator = FakeCloudAuthenticator()
        let cloud = CloudTestFixtures.model(fake, authenticator: authenticator)

        await cloud.signIn()
        let firstCompletion = authenticator.completion
        await cloud.cancelSignIn()

        fake.authStartResult = CloudAuthAttempt(
            url: URL(string: "https://example.com/auth?state=state-attempt-2")!,
            attemptId: "attempt-2"
        )
        await cloud.signIn()
        #expect(cloud.phase == .authorizing)
        let cancelsBeforeLateCompletion = fake.authCancelCount

        firstCompletion?(nil, NSError(domain: "test", code: 1))
        try await Task.sleep(for: .milliseconds(20))

        #expect(cloud.phase == .authorizing)
        #expect(fake.authCancelCount == cancelsBeforeLateCompletion)
    }

    @Test("sign-out during an in-flight connect does not open a host")
    func signOutDuringConnectDoesNotOpenHost() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        fake.connectGateEnabled = true
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.restore()
        #expect(cloud.account != nil)
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "none")]
        await cloud.refreshDirectory()
        let target = try #require(cloud.directory.hosts.first)

        let connect = Task { await cloud.connect(target) }
        await fake.waitForConnectStart()
        #expect(cloud.isConnectingHostId == "host-a")

        await cloud.signOut()
        #expect(cloud.phase == .signedOut)
        #expect(cloud.isConnectingHostId == nil)

        fake.releaseConnect()
        await connect.value

        #expect(opened.isEmpty)
        #expect(cloud.isConnectingHostId == nil)
    }

    @Test("a stale sign-out completion cannot sign out a newer sign-in attempt")
    func staleSignOutCannotSignOutNextAttempt() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        let authenticator = FakeCloudAuthenticator()
        let cloud = CloudTestFixtures.model(fake, authenticator: authenticator)
        var signedOut = false
        cloud.onSignedOut = { signedOut = true }
        await cloud.restore()
        #expect(cloud.account != nil)

        fake.signOutGateEnabled = true
        let oldSignOut = Task { await cloud.signOut() }
        await fake.waitForSignOutStart()
        cloud.markSignedOutLocally(pending: false)
        fake.authStartResult = CloudAuthAttempt(
            url: URL(string: "https://example.com/auth?state=state-attempt-new")!,
            attemptId: "attempt-new"
        )
        let signIn = Task { await cloud.signIn() }
        try await Task.sleep(for: .milliseconds(20))
        #expect(cloud.phase == .authorizing)

        fake.releaseSignOut()
        await oldSignOut.value
        await signIn.value

        #expect(cloud.phase == .authorizing)
        #expect(!signedOut)
        await cloud.cancelSignIn()
    }

    @Test("a local sign-out cancels an in-flight system authentication sheet")
    func localSignOutCancelsSystemAuthentication() async throws {
        let fake = FakeCloudAccountService()
        fake.authStartResult = CloudAuthAttempt(
            url: URL(string: "https://example.com/auth?state=state-attempt-live")!,
            attemptId: "attempt-live"
        )
        let authenticator = FakeCloudAuthenticator()
        let cloud = CloudTestFixtures.model(fake, authenticator: authenticator)

        await cloud.signIn()
        #expect(cloud.phase == .authorizing)
        cloud.markSignedOutLocally(pending: false)

        #expect(cloud.phase == .signedOut)
        #expect(!cloud.isAuthPresented)
        #expect(authenticator.cancelCount == 1)

        authenticator.finish(error: NSError(domain: "test", code: 1))
        try await Task.sleep(for: .milliseconds(20))
        #expect(cloud.phase == .signedOut)
    }

    @Test("Host directory actions are ignored while a sign-out is pending")
    func directoryActionsIgnoredDuringSignOut() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        fake.connectGateEnabled = false
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()
        let eligible = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })
        let authorized = try #require(cloud.directory.hosts.first { $0.hostId == "host-b" })

        fake.signOutGateEnabled = true
        let signOut = Task { await cloud.signOut() }
        await fake.waitForSignOutStart()
        cloud.openHost(authorized)
        await cloud.connect(eligible)

        #expect(opened.isEmpty)
        #expect(fake.connectHostIds.isEmpty)

        fake.releaseSignOut()
        await signOut.value
        #expect(cloud.phase == .signedOut)
    }

    @Test("a local sign-out clears a pending sign-out's single-flight flag")
    func localSignOutSupersedesPendingSignOut() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        fake.authCompleteResult = CloudTestFixtures.account
        let authenticator = FakeCloudAuthenticator()
        let cloud = CloudTestFixtures.model(fake, authenticator: authenticator)
        await cloud.restore()
        #expect(cloud.account != nil)

        fake.signOutGateEnabled = true
        let oldSignOut = Task { await cloud.signOut() }
        await fake.waitForSignOutStart()
        cloud.markSignedOutLocally(pending: false)

        fake.authStartResult = CloudAuthAttempt(
            url: URL(string: "https://example.com/auth?state=state-attempt-resume")!,
            attemptId: "attempt-resume"
        )
        let signIn = Task { await cloud.signIn() }
        try await Task.sleep(for: .milliseconds(20))
        #expect(cloud.phase == .authorizing)
        authenticator.finish(
            callbackURL: URL(
                string: "whalerein://auth/callback?code=ok&state=state-attempt-resume"
            )!
        )
        try await Task.sleep(for: .milliseconds(20))
        #expect(cloud.phase == .signedIn(CloudTestFixtures.account))
        await signIn.value

        fake.signOutGateEnabled = false
        await cloud.signOut()
        #expect(cloud.phase == .signedOut)

        fake.releaseSignOut()
        await oldSignOut.value
        #expect(cloud.phase == .signedOut)
    }
}

@MainActor
private final class ConfirmedHostOverrideService: CloudAccountService {
    private let base: FakeCloudAccountService
    var confirmedHostId: String?

    init(base: FakeCloudAccountService) {
        self.base = base
    }

    func cloudAuthStart() async throws -> CloudAuthAttempt {
        try await base.cloudAuthStart()
    }

    func cloudAuthComplete(callbackURL: URL) async throws -> CloudAccount {
        try await base.cloudAuthComplete(callbackURL: callbackURL)
    }

    func cloudAuthCancel() async {
        await base.cloudAuthCancel()
    }

    func cloudStatus() async throws -> CloudAccountStatus {
        try await base.cloudStatus()
    }

    func cloudRefreshStatus() async throws -> CloudAccount {
        try await base.cloudRefreshStatus()
    }

    func cloudSignOut() async throws -> Bool {
        try await base.cloudSignOut()
    }

    func cloudAccountSessions() async throws -> [CloudAccountSession] {
        try await base.cloudAccountSessions()
    }

    func cloudRevokeSession(id: String) async throws -> CloudAccountSessionState {
        try await base.cloudRevokeSession(id: id)
    }

    func cloudRevokeAllSessions() async throws -> CloudAccountSessionState {
        try await base.cloudRevokeAllSessions()
    }

    func cloudHosts() async throws -> [CloudDirectoryHost] {
        try await base.cloudHosts()
    }

    func connectCloud(hostId: String) async throws -> CloudConnectResult {
        let confirmed = try await base.connectCloud(hostId: hostId)
        guard let confirmedHostId else { return confirmed }
        return CloudConnectResult(
            operationId: confirmed.operationId,
            hostId: confirmedHostId,
            deviceId: confirmed.deviceId,
            fingerprint: confirmed.fingerprint
        )
    }
}
