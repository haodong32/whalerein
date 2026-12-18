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
}
