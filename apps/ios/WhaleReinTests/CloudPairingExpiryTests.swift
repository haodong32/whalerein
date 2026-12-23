// Regressions for B-61 on iOS: a Cloud pairing-authorization expiry (409
// `authorization_expired` from `/hosts/{id}/pairing`) is a recoverable connect
// failure. Core deliberately keeps the signed-in shell for it, so iOS must
// surface the connect error and keep the Cloud account signed in instead of
// ending the session the way `.security` does.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Cloud connect pairing expiry")
@MainActor
struct CloudPairingExpiryTests {
    private func expiryFfiError() -> FfiError {
        .App(AppError(code: .authorizationExpired, retryable: true))
    }

    private func expiryError() -> SessionServiceError {
        SessionServiceError(AppStateBridge.appErrorCode(expiryFfiError().code))
    }

    @Test("appErrorCode maps pairing authorization expiry distinctly from session loss")
    func connectKeepsPairingExpiryDistinctFromSessionLoss() {
        #expect(AppStateBridge.appErrorCode(.authorizationExpired) == .authorizationExpired)
        #expect(expiryError().code == .authorizationExpired)
        #expect(AppStateBridge.appErrorCode(.unauthorized) == .security)
        #expect(AppStateBridge.appErrorCode(.authenticationRequired) == .security)
        #expect(AppStateBridge.appErrorCode(.revoked) == .revoked)
        #expect(AppStateBridge.appErrorCode(.hostOffline) == .hostOffline)
        #expect(AppStateBridge.appErrorCode(.conflict) == .conflict)

        #expect(L10nKey.errorKey(for: .authorizationExpired) == .errorAuthorizationExpired)
        #expect(L10nKey.errorKey(for: expiryError().code) == .errorAuthorizationExpired)
    }

    @Test("an explicit connect expiry surfaces a connect failure and keeps the account signed in")
    func explicitConnectExpiryKeepsSignedInSession() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "none")]
        fake.connectGateEnabled = false
        let cloud = CloudTestFixtures.model(fake)
        var signedOut = 0
        var opened: [String] = []
        cloud.onSignedOut = { signedOut += 1 }
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore(allowAutoRoute: false)
        let host = try #require(cloud.directory.hosts.first)
        let epoch = cloud.connectionEpoch

        fake.connectError = expiryError()
        await cloud.connect(host)

        #expect(cloud.phase.isSignedIn, "Core keeps the account signed in for a pairing expiry")
        #expect(cloud.account == CloudTestFixtures.account)
        #expect(cloud.errorCode == .authorizationExpired)
        #expect(!cloud.logoutPending)
        #expect(signedOut == 0, "a pairing expiry is not a session revocation")
        #expect(cloud.connectionEpoch == epoch, "no session reset epoch may be started")
        #expect(cloud.directory.hosts.map(\.hostId) == ["host-a"])
        #expect(cloud.isDirectoryFresh)
        #expect(cloud.isConnectingHostId == nil)
        #expect(!cloud.isPresentingDevicesSheet)
        #expect(opened.isEmpty)

        // Core retires only the expired pending pairing, so connecting again
        // while the same account stays signed in can succeed.
        fake.connectError = nil
        await cloud.connect(host)
        #expect(opened == ["host-a"], "retry after expiry must open the computer")
        #expect(cloud.errorCode == nil)
        #expect(cloud.phase.isSignedIn)
        #expect(cloud.connectionEpoch == epoch)
    }

    @Test("an auto-connect expiry keeps the account signed in and shows the connect failure")
    func autoConnectExpiryKeepsSignedInSession() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "none")]
        let cloud = CloudTestFixtures.model(fake)
        var signedOut = 0
        var opened: [String] = []
        cloud.onSignedOut = { signedOut += 1 }
        cloud.onOpenHost = { opened.append($0) }
        fake.connectError = expiryError()

        // Single eligible online Host: restore auto-connects it.
        await cloud.restore()

        #expect(fake.connectHostIds == ["host-a"], "the expiry must come from the auto-connect")
        #expect(cloud.phase.isSignedIn)
        #expect(cloud.account == CloudTestFixtures.account)
        #expect(cloud.errorCode == .authorizationExpired)
        #expect(!cloud.logoutPending)
        #expect(signedOut == 0)
        #expect(opened.isEmpty)
        #expect(cloud.autoConnectingHostName == nil, "the auto-connect progress must end")
        #expect(cloud.directory.hosts.map(\.hostId) == ["host-a"])
        #expect(cloud.isDirectoryFresh)
    }

    @Test("a session-loss connect refusal still ends the Cloud session")
    func connectSessionLossStillEndsSession() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "none")]
        fake.connectGateEnabled = false
        let cloud = CloudTestFixtures.model(fake)
        var signedOut = 0
        cloud.onSignedOut = { signedOut += 1 }
        await cloud.restore(allowAutoRoute: false)
        let host = try #require(cloud.directory.hosts.first)

        // The same bridge mapping path for a 401/session-revoked refusal.
        fake.connectError = SessionServiceError(
            AppStateBridge.appErrorCode(.unauthorized)
        )
        await cloud.connect(host)

        #expect(cloud.phase == .signedOut)
        #expect(cloud.account == nil)
        #expect(cloud.errorCode == .revoked)
        #expect(cloud.logoutPending)
        #expect(signedOut == 1, "session loss must still end the signed-in Cloud UI")
        #expect(cloud.directory == .idle)
    }

    @Test("the pairing-expiry copy is localized and does not use Host-pairing wording")
    func pairingExpiryCopy() throws {
        let root = try #require(
            URL(fileURLWithPath: #filePath)
                .deletingLastPathComponent()
                .deletingLastPathComponent()
                .appendingPathComponent("WhaleRein")
        )
        let data = try Data(contentsOf: root.appendingPathComponent("Resources/Localizable.xcstrings"))
        let json = try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        let strings = try #require(json["strings"] as? [String: Any])
        let entry = try #require(strings["error.authorizationExpired"] as? [String: Any])
        let localizations = try #require(entry["localizations"] as? [String: Any])

        for language in ["en", "zh-Hans"] {
            let loc = try #require(localizations[language] as? [String: Any])
            let unit = try #require(loc["stringUnit"] as? [String: Any])
            let value = try #require(unit["value"] as? String)
            #expect(value.contains("pairing authorization expired")
                || value.contains("配对授权已过期"))
            #expect(!value.contains("Pair again") && !value.contains("重新配对"))
            #expect(!value.contains("Host") && !value.contains("主机"))
        }
    }
}
