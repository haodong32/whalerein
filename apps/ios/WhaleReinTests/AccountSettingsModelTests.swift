// Settings account presentation: Core's shell status projection, overview
// generations and default-Host selection. Cloud app-session management was
// removed with its Settings surface; sign-out remains covered by
// CloudSignInModel and AppRuntime tests.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Account settings overview")
@MainActor
struct AccountSettingsModelTests {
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
        let model = AccountSettingsModel(bridge: bridge)

        // Fence the first pass's status read; fail it once released so only a
        // generation-guarded late result could surface it.
        var releaseFirst: CheckedContinuation<Void, Never>?
        var refreshCalls = 0
        bridge.dispatchInterceptor = { action, _ in
            guard case .refreshShell = action else { return false }
            refreshCalls += 1
            if refreshCalls == 1 {
                await withCheckedContinuation { releaseFirst = $0 }
                throw ShellError(.timeout)
            }
            return false
        }

        let older = Task { await model.loadOverview() }
        while refreshCalls < 1 { await Task.yield() }
        let newer = Task { await model.loadOverview() }
        await newer.value
        let newerHosts = model.hosts
        #expect(!newerHosts.isEmpty)
        #expect(model.shell?.accountPhase == .signedIn)

        // Release the superseded pass: its failure must be dropped.
        releaseFirst?.resume()
        await older.value

        #expect(model.shell?.accountPhase == .signedIn)
        #expect(model.statusError == nil)
        #expect(model.hosts == newerHosts)
    }

    @Test("a failed default-Host selection restores the previous selection")
    func defaultHostFailureRestoresPreviousSelection() async throws {
        let bridge = try AppStateBridge.fixture("""
        {
          "host_id": "old-host",
          "active_session": "",
          "sessions": []
        }
        """)
        _ = await bridge.selectDefaultHost("old-host")
        let model = AccountSettingsModel(bridge: bridge)
        await model.loadStatus()
        #expect(model.defaultHostId == "old-host")

        await model.selectDefaultHost("missing-host")

        #expect(model.defaultHostId == "old-host")
        #expect(model.defaultHostError != nil)
    }
}
