// Settings account presentation: typed status, overview generations and
// default-Host selection. Cloud app-session management was removed with its
// Settings surface; sign-out remains covered by CloudSignInModel and
// AppRuntime tests.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@MainActor
final class FakeInstanceStatusService: InstanceStatusService {
    var status: InstanceStatus
    var statusError: Error?
    var selectDefaultHostError: Error?

    init(status: InstanceStatus) {
        self.status = status
    }

    func instanceStatus() async throws -> InstanceStatus {
        if let statusError { throw statusError }
        return status
    }

    func defaultHost() async throws -> String? { status.defaultHost }

    func selectDefaultHost(hostId: String) async throws {
        if let selectDefaultHostError { throw selectDefaultHostError }
    }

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
}

@Suite("Account settings overview")
@MainActor
struct AccountSettingsModelTests {
    private func status(
        service: WhaleRein.InstanceServiceKind = .cloud,
        accountState: WhaleRein.InstanceAccountState = .signedIn,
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
            statusService: statusService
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

    @Test("a failed default-Host selection restores the previous selection")
    func defaultHostFailureRestoresPreviousSelection() async throws {
        let statusService = FakeInstanceStatusService(
            status: status(defaultHost: "old-host")
        )
        let model = AccountSettingsModel(
            bridge: nil,
            statusService: statusService
        )
        await model.loadStatus()
        #expect(model.defaultHostId == "old-host")

        statusService.selectDefaultHostError = SessionServiceError(.timeout)
        await model.selectDefaultHost("new-host")

        #expect(model.defaultHostId == "old-host")
        #expect(model.defaultHostError == .timeout)
    }
}
