// Cloud app-session listing and scoped revocation through the real
// AccountSettingsModel paths used by Settings.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@MainActor
final class FakeInstanceStatusService: InstanceStatusService {
    var status: InstanceStatus
    var currentSessionId: String?
    var statusError: Error?
    var selectDefaultHostError: Error?

    init(status: InstanceStatus, currentSessionId: String? = nil) {
        self.status = status
        self.currentSessionId = currentSessionId
    }

    func instanceStatus() async throws -> InstanceStatus {
        if let statusError { throw statusError }
        return status
    }

    func defaultHost() async throws -> String? { status.defaultHost }

    func selectDefaultHost(hostId: String) async throws {
        if let selectDefaultHostError { throw selectDefaultHostError }
    }

    func currentCloudSessionId() async throws -> String? { currentSessionId }
}

@MainActor
final class GatedInstanceStatusService: InstanceStatusService {
    private(set) var statusRequestCount = 0
    private var pending: [CheckedContinuation<InstanceStatus, Error>] = []

    func instanceStatus() async throws -> InstanceStatus {
        statusRequestCount += 1
        return try await withCheckedThrowingContinuation { continuation in
            pending.append(continuation)
        }
    }

    func release(_ index: Int, with result: Result<InstanceStatus, Error>) {
        guard pending.indices.contains(index) else { return }
        pending.remove(at: index).resume(with: result)
    }

    func defaultHost() async throws -> String? { nil }
    func selectDefaultHost(hostId: String) async throws {}
    func currentCloudSessionId() async throws -> String? { nil }
}

@Suite("Account settings app sessions")
@MainActor
struct AccountSettingsModelTests {
    private func status(
        service: InstanceServiceKind = .cloud,
        accountState: InstanceAccountState = .signedIn,
        defaultHost: String? = nil
    ) -> InstanceStatus {
        InstanceStatus(
            service: service,
            testingEnvironment: nil,
            instanceId: "cloud-production",
            accountState: accountState,
            remoteSignoutPending: false,
            defaultHost: defaultHost,
            deviceAccess: .ready,
            configPath: "/tmp/config.toml",
            dataDir: "/tmp"
        )
    }

    private func session(
        _ id: String,
        state: CloudAccountSessionState = .active
    ) -> CloudAccountSession {
        CloudAccountSession(
            sessionId: id,
            instanceId: "cloud-production",
            expiresAt: 1_800_000_000,
            state: state
        )
    }

    private func makeModel(
        currentSessionId: String? = "session-current",
        sessions: [CloudAccountSession] = [
            CloudAccountSession(
                sessionId: "session-current",
                instanceId: "cloud-production",
                expiresAt: 1_800_000_000,
                state: .active
            ),
            CloudAccountSession(
                sessionId: "session-other",
                instanceId: "cloud-production",
                expiresAt: 1_800_000_000,
                state: .active
            )
        ]
    ) -> (AccountSettingsModel, FakeCloudAccountService) {
        let statusService = FakeInstanceStatusService(
            status: status(),
            currentSessionId: currentSessionId
        )
        let cloud = FakeCloudAccountService()
        cloud.sessions = sessions
        let model = AccountSettingsModel(
            bridge: nil,
            statusService: statusService,
            cloud: cloud
        )
        return (model, cloud)
    }

    @Test("loading presents loading, never empty, until the read completes")
    func loadingPresentation() async throws {
        let (model, cloud) = makeModel()
        cloud.sessionsGateEnabled = true
        #expect(model.sessionsPresentation == .loading)

        let load = Task { await model.load() }
        await cloud.waitForSessionsStart()
        #expect(model.sessionsPresentation == .loading)

        cloud.releaseSessions()
        await load.value

        guard case .list(let sessions) = model.sessionsPresentation else {
            Issue.record("expected list after release, got \(model.sessionsPresentation)")
            return
        }
        #expect(sessions.map(\.sessionId) == ["session-current", "session-other"])
        #expect(sessions.map(\.isCurrent) == [true, false])
    }

    @Test("a failed session read renders an error state with retry, not empty")
    func failedPresentation() async throws {
        let (model, cloud) = makeModel()
        cloud.sessionsError = SessionServiceError(.timeout)

        await model.load()

        #expect(model.sessionsPresentation == .failed(.timeout))
        #expect(model.sessions.isEmpty)
        #expect(model.sessionsError == .timeout)
    }

    @Test("revoking the current session goes through revoke and notifies sign-out")
    func revokeCurrentSessionNotifiesSignedOut() async throws {
        let (model, cloud) = makeModel()
        var signedOut: [Bool] = []
        model.onSignedOut = { signedOut.append($0) }
        await model.load()

        let current = try #require(model.sessions.first(where: { $0.isCurrent }))
        await model.revoke(session: current)

        #expect(cloud.revokedSessionIds == ["session-current"])
        #expect(signedOut == [false])
        #expect(model.lastRevocation?.scope == .one("session-current"))
        #expect(model.lastRevocation?.state == .revoked)
        #expect(model.revocationError == nil)
    }

    @Test("revoking another session updates that row without signing out")
    func revokeOtherSessionKeepsCurrent() async throws {
        let (model, cloud) = makeModel()
        var signedOut: [Bool] = []
        model.onSignedOut = { signedOut.append($0) }
        await model.load()

        let other = try #require(model.sessions.first(where: { !$0.isCurrent }))
        await model.revoke(session: other)

        #expect(cloud.revokedSessionIds == ["session-other"])
        #expect(signedOut.isEmpty)
        let updated = Dictionary(uniqueKeysWithValues: model.sessions.map { ($0.sessionId, $0.state) })
        #expect(updated["session-other"] == .revoked)
        #expect(updated["session-current"] == .active)
    }

    @Test("revoking all sessions with a pending result notifies a pending sign-out")
    func revokeAllPendingNotifiesSignedOut() async throws {
        let (model, cloud) = makeModel()
        cloud.revokeAllState = .pending
        var signedOut: [Bool] = []
        model.onSignedOut = { signedOut.append($0) }
        await model.load()

        await model.revokeAllSessions()

        #expect(cloud.revokeAllCount == 1)
        #expect(signedOut == [true])
        #expect(model.lastRevocation?.scope == .all)
        #expect(model.lastRevocation?.state == .pending)
        #expect(model.statusKey == .settingsAppSessionsPending)
        #expect(model.sessions.allSatisfy { $0.state == .pending })
    }

    @Test("a failed revocation keeps the list and surfaces the error")
    func revokeFailureKeepsList() async throws {
        let (model, cloud) = makeModel()
        cloud.revokeError = SessionServiceError(.timeout)
        var signedOut: [Bool] = []
        model.onSignedOut = { signedOut.append($0) }
        await model.load()

        let other = try #require(model.sessions.first(where: { !$0.isCurrent }))
        await model.revoke(session: other)

        #expect(signedOut.isEmpty)
        #expect(model.revocationError == .timeout)
        #expect(model.isBusy == false)
        #expect(model.sessions.count == 2)
        #expect(model.sessions.first(where: { $0.sessionId == "session-other" })?.state == .active)
    }

    @Test("a fresh load clears a prior revocation banner after sign-out/sign-in")
    func reloadClearsStaleRevocationFeedback() async throws {
        let (model, cloud) = makeModel()
        cloud.revokeAllState = .revoked
        await model.load()
        await model.revokeAllSessions()
        #expect(model.lastRevocation != nil)
        #expect(model.statusKey != nil)

        await model.load()

        #expect(model.lastRevocation == nil)
        #expect(model.statusKey == nil)
        #expect(model.sessions.count == 2)
    }

    @Test("a stale session listing cannot overwrite a completed revocation")
    func staleSessionListingCannotOverwriteRevocation() async throws {
        let (model, cloud) = makeModel()
        var signedOut: [Bool] = []
        model.onSignedOut = { signedOut.append($0) }
        await model.load()
        let current = try #require(model.sessions.first(where: { $0.isCurrent }))
        let before = cloud.sessionsRequestCount
        cloud.sessionsGateEnabled = true

        let load = Task { await model.loadSessions() }
        var spins = 0
        while cloud.sessionsRequestCount == before && spins < 200 {
            spins += 1
            await Task.yield()
        }
        #expect(cloud.sessionsRequestCount > before)

        await model.revoke(session: current)
        cloud.releaseSessions()
        await load.value

        #expect(model.sessions.first(where: { $0.sessionId == current.sessionId })?.state == .revoked)
        #expect(signedOut == [false])
    }

    @Test("real revoke through the runtime wiring clears Cloud sign-in presentation")
    func revokedCurrentSessionClearsRuntimeCloudState() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        let signInService = FakeCloudAccountService()
        signInService.account = CloudTestFixtures.account
        signInService.hosts = []
        let cloudSignIn = CloudTestFixtures.model(signInService)
        runtime.cloudSignIn = cloudSignIn
        await cloudSignIn.restore()
        #expect(cloudSignIn.account != nil)

        let statusService = FakeInstanceStatusService(
            status: status(),
            currentSessionId: "session-current"
        )
        let accountCloud = FakeCloudAccountService()
        accountCloud.sessions = [
            CloudAccountSession(
                sessionId: "session-current",
                instanceId: "cloud-production",
                expiresAt: 1_800_000_000,
                state: .active
            ),
            CloudAccountSession(
                sessionId: "session-other",
                instanceId: "cloud-production",
                expiresAt: 1_800_000_000,
                state: .active
            )
        ]
        let settings = AccountSettingsModel(
            bridge: nil,
            statusService: statusService,
            cloud: accountCloud
        )
        runtime.accountSettings = settings
        runtime.installCallbacks()

        await settings.load()
        let current = try #require(settings.sessions.first(where: { $0.isCurrent }))
        await settings.revoke(session: current)

        #expect(accountCloud.revokedSessionIds == ["session-current"])
        #expect(cloudSignIn.account == nil)
        #expect(cloudSignIn.phase == .signedOut)
        #expect(runtime.isPaired == false)
        #expect(runtime.conversation == nil)
        #expect(runtime.rootState == .restoring)
    }

    @Test("the app-session section is limited to signed-in Cloud instances")
    func appSessionsVisibility() async throws {
        let (signedIn, _) = makeModel()
        await signedIn.load()
        #expect(signedIn.showsAppSessions)

        let signedOut = AccountSettingsModel(
            bridge: nil,
            statusService: FakeInstanceStatusService(
                status: status(accountState: .signedOut),
                currentSessionId: nil
            ),
            cloud: FakeCloudAccountService()
        )
        await signedOut.load()
        #expect(!signedOut.showsAppSessions)
        #expect(signedOut.sessionsPresentation == .empty)

        let standalone = AccountSettingsModel(
            bridge: nil,
            statusService: FakeInstanceStatusService(
                status: status(service: .standalone, accountState: .notApplicable),
                currentSessionId: nil
            ),
            cloud: FakeCloudAccountService()
        )
        await standalone.load()
        #expect(!standalone.showsAppSessions)
        #expect(standalone.sessionsPresentation == .empty)
    }

    @Test("loadOverview loads status without fetching Cloud app sessions")
    func loadOverviewSkipsAppSessions() async throws {
        let (model, cloud) = makeModel()
        cloud.sessionsError = SessionServiceError(.unavailable)

        await model.loadOverview()

        #expect(model.status?.service == .cloud)
        #expect(model.statusError == nil)
        #expect(model.sessionsError == nil)
        #expect(model.sessions.isEmpty)
    }

    @Test("loadOverview clears sessions loaded for an earlier account visit")
    func loadOverviewClearsLoadedSessions() async throws {
        let (model, _) = makeModel()

        await model.load()
        #expect(!model.sessions.isEmpty)

        await model.loadOverview()

        #expect(model.sessions.isEmpty)
        #expect(model.sessionsPresentation == .empty)
    }

    @Test("loadOverview ignores a session listing that is already in flight")
    func loadOverviewInvalidatesInFlightSessionListing() async throws {
        let (model, cloud) = makeModel()
        await model.loadStatus()
        cloud.sessionsGateEnabled = true

        let load = Task { await model.loadSessions() }
        await cloud.waitForSessionsStart()

        await model.loadOverview()
        cloud.releaseSessions()
        await load.value

        #expect(model.sessions.isEmpty)
        #expect(model.sessionsPresentation == .empty)
    }

    @Test("a revoked account status read reports the access failure")
    func revokedStatusReadReportsAccessFailure() async throws {
        let bridge = try AppStateBridge.fixture("""
        {
          "host_id": "studio-mac",
          "active_session": "",
          "shell_revoked": true,
          "sessions": []
        }
        """)
        let model = AccountSettingsModel(bridge: bridge)

        await model.loadStatus()
        for _ in 0..<100 where bridge.shell?.access != AccessState.revoked {
            try? await Task.sleep(for: .milliseconds(10))
        }

        #expect(model.statusError == .revoked)
        #expect(bridge.shell?.access == AccessState.revoked)
    }

    @Test("an older overview cannot overwrite a newer status or Host projection")
    func olderOverviewCannotOverwriteNewerStatusOrHosts() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let statusService = GatedInstanceStatusService()
        let model = AccountSettingsModel(
            bridge: bridge,
            statusService: statusService,
            cloud: FakeCloudAccountService()
        )

        let older = Task { await model.loadOverview() }
        while statusService.statusRequestCount < 1 {
            await Task.yield()
        }
        let newer = Task { await model.loadOverview() }
        while statusService.statusRequestCount < 2 {
            await Task.yield()
        }

        statusService.release(1, with: .success(status(accountState: .signedIn)))
        await newer.value
        let newerHosts = model.hosts
        #expect(!newerHosts.isEmpty)
        #expect(model.status?.accountState == .signedIn)

        statusService.release(0, with: .success(status(accountState: .signedOut)))
        await older.value

        #expect(model.status?.accountState == .signedIn)
        #expect(model.statusError == nil)
        #expect(model.hosts == newerHosts)
    }

    @Test("opening an overview during revocation keeps the operation busy")
    func overviewDuringRevokeDoesNotClearBusyState() async throws {
        let (model, cloud) = makeModel()
        await model.load()
        let currentRow = model.sessions.first { $0.isCurrent }
        let current = try #require(currentRow)
        cloud.revokeGateEnabled = true

        let revocation = Task { await model.revoke(session: current) }
        while cloud.revokeRequestCount == 0 {
            await Task.yield()
        }
        #expect(model.isBusy)

        await model.loadOverview()

        #expect(model.isBusy)
        #expect(model.revokingScope == .one(current.sessionId))
        #expect(model.sessions.count == 2)

        // A second revocation while the first is in flight must be rejected.
        let other = try #require(model.sessions.first(where: { !$0.isCurrent }))
        await model.revoke(session: other)
        #expect(cloud.revokeRequestCount == 1)

        cloud.releaseRevoke(state: .revoked)
        await revocation.value
        #expect(!model.isBusy)
        #expect(model.lastRevocation?.scope == .one(current.sessionId))
    }

    @Test("a failed default-Host selection restores the previous selection")
    func defaultHostFailureRestoresPreviousSelection() async throws {
        let statusService = FakeInstanceStatusService(
            status: status(defaultHost: "old-host"),
            currentSessionId: "session-current"
        )
        let model = AccountSettingsModel(
            bridge: nil,
            statusService: statusService,
            cloud: FakeCloudAccountService()
        )
        await model.loadStatus()
        #expect(model.defaultHostId == "old-host")

        statusService.selectDefaultHostError = SessionServiceError(.timeout)
        await model.selectDefaultHost("new-host")

        #expect(model.defaultHostId == "old-host")
        #expect(model.defaultHostError == .timeout)
    }
}
