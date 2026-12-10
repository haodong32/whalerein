// Stack-backed Integration plan.
//
// These tests exercise the real Swift -> UniFFI -> Rust Core path against the
// disposable loopback stack started by `tools/ios-stack/ios_stack.py`. No
// fixture SessionService is used here. Configuration comes from
// `WHALEREIN_IOS_STACK_*` environment variables injected into the generated
// `.xctestrun` by `apps/ios/scripts/test-integration.sh`.
//
// The stack is shared and stateful: tests reset the fixture to idle where it
// matters and compare against the contract's current expected transcript.
// Invitation URIs, control tokens, message text and draft text are never
// printed.

import Foundation
import XCTest
import WhaleReinMobile
@testable import WhaleRein

// MARK: - Environment and control client

struct StackUnavailable: Error {
    let reason: String
}

struct StackEnvironment {
    let accessURL: URL
    let mqttURL: String
    let invitation: String
    let hostId: String
    let sessionId: String
    let controlURL: URL
    let controlToken: String
    let expectedRevision: String
    let teardownMarker: String

    static func process() throws -> StackEnvironment {
        let values = ProcessInfo.processInfo.environment
        func require(_ key: String) throws -> String {
            guard let value = values[key], !value.isEmpty else {
                throw StackUnavailable(reason: "missing \(key)")
            }
            return value
        }
        guard let access = URL(string: try require("WHALEREIN_IOS_STACK_ACCESS_URL")),
              let control = URL(string: try require("WHALEREIN_IOS_STACK_CONTROL_URL")) else {
            throw StackUnavailable(reason: "invalid stack URL")
        }
        return StackEnvironment(
            accessURL: access,
            mqttURL: try require("WHALEREIN_IOS_STACK_MQTT_URL"),
            invitation: try require("WHALEREIN_IOS_STACK_INVITATION_URI"),
            hostId: try require("WHALEREIN_IOS_STACK_HOST_ID"),
            sessionId: try require("WHALEREIN_IOS_STACK_SESSION_ID"),
            controlURL: control,
            controlToken: try require("WHALEREIN_IOS_STACK_CONTROL_TOKEN"),
            expectedRevision: try require("WHALEREIN_IOS_STACK_EXPECTED_REVISION"),
            teardownMarker: try require("WHALEREIN_IOS_STACK_TEARDOWN_MARKER")
        )
    }

    static let skipReason = """
        The live iOS loopback stack is not configured. Start it with \
        `python3 tools/ios-stack/ios_stack.py up` and run \
        `apps/ios/scripts/test-integration.sh`, which injects the \
        WHALEREIN_IOS_STACK_* variables into the test runner.
        """
}

struct StackControlError: Error {
    let status: Int
    let code: String
}

struct StackControl {
    let baseURL: URL
    let token: String

    func seedEvent(_ kind: String) async throws {
        _ = try await post("v1/seed-event", body: ["kind": kind])
    }

    func stopBroker() async throws {
        _ = try await post("v1/broker", body: ["action": "stop"])
    }

    func startBroker() async throws {
        _ = try await post("v1/broker", body: ["action": "start"])
    }

    func restartBroker() async throws {
        _ = try await post("v1/restart", body: ["target": "broker"])
    }

    func freshInvitation() async throws -> String {
        let data = try await get("v1/invitation?refresh=1")
        guard let invitation = data["invitation_uri"] as? String, !invitation.isEmpty else {
            throw StackControlError(status: 200, code: "missing_invitation")
        }
        return invitation
    }

    func status() async throws -> [String: Any] {
        try await get("v1/status")
    }

    private func get(_ path: String) async throws -> [String: Any] {
        try await request(method: "GET", path: path, body: nil)
    }

    private func post(_ path: String, body: [String: Any]) async throws -> [String: Any] {
        try await request(method: "POST", path: path, body: body)
    }

    private func request(method: String, path: String, body: [String: Any]?) async throws -> [String: Any] {
        guard let url = URL(string: path, relativeTo: baseURL) else {
            throw StackControlError(status: 0, code: "invalid_control_url")
        }
        var request = URLRequest(url: url)
        request.httpMethod = method
        request.timeoutInterval = 120
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        if let body {
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = try JSONSerialization.data(withJSONObject: body)
        }
        let (data, response) = try await URLSession.shared.data(for: request)
        let status = (response as? HTTPURLResponse)?.statusCode ?? 0
        guard (200..<300).contains(status) else {
            throw StackControlError(status: status, code: "http_error")
        }
        guard let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              object["ok"] as? Bool == true else {
            throw StackControlError(status: status, code: "invalid_response")
        }
        return object["data"] as? [String: Any] ?? [:]
    }
}

// MARK: - Live service harness

enum StackServiceKind {
    case standalone
    /// A real Cloud instance whose official origins come from Core's built-in
    /// environment catalog. Used only to exercise the local account boundary;
    /// no live Cloud session is claimed.
    case cloudStaging
}

@MainActor
final class LiveCase {
    let environment: StackEnvironment
    let control: StackControl
    let kind: StackServiceKind
    let keychainService: String
    let keychain: KeychainSecretStore
    let dataDirectory: URL
    var service: LiveSessionService!

    init(environment: StackEnvironment, kind: StackServiceKind = .standalone) async throws {
        self.environment = environment
        self.control = StackControl(baseURL: environment.controlURL, token: environment.controlToken)
        self.kind = kind
        let identifier = UUID().uuidString.lowercased()
        self.keychainService = "\(AppStorageLocations.keychainService).integration.\(identifier)"
        self.keychain = KeychainSecretStore(service: keychainService)
        self.dataDirectory = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinIntegration-\(identifier)", isDirectory: true)
        try FileManager.default.createDirectory(at: dataDirectory, withIntermediateDirectories: true)
        self.service = try await makeService()
    }

    private func makeService() async throws -> LiveSessionService {
        let document = AppStorageLocations.appConfigurationURL(in: dataDirectory)
        let store = try AppConfigurationStore(documentPath: document.path)
        switch kind {
        case .standalone:
            let standalone = AppInstanceInput(
                id: "standalone",
                service: .standalone,
                environment: nil,
                dataDirectory: "instances/standalone/data",
                standaloneCAPEM: nil
            )
            try store.save(standalone)
            try store.activate(id: "standalone")
        case .cloudStaging:
            let staging = AppInstanceInput(
                id: "cloud-staging",
                service: .cloud,
                environment: .staging,
                dataDirectory: "instances/cloud-staging/data",
                standaloneCAPEM: nil
            )
            try store.save(staging)
            try store.activate(id: "cloud-staging")
        }
        let instance = store.activeInstance
        return try await LiveSessionService.open(
            configPath: instance.configPath,
            appVersion: "0.1.0-integration",
            instanceId: instance.id
        ) { [keychain] in
            keychain
        }
    }

    /// Drops the current Core instance (releasing its instance lock), then
    /// creates a new one over the same data directory and Keychain namespace.
    func recreate() async throws {
        // A process restart releases the old Core instance before the
        // replacement opens the same profile.
        try await Task.sleep(for: .milliseconds(700))
        service = nil
        try await Task.sleep(for: .milliseconds(300))
        service = try await makeService()
    }

    func cleanup() {
        service = nil
        try? keychain.removeAll()
        try? FileManager.default.removeItem(at: dataDirectory)
    }

    func pairFreshInvitation() async throws -> PairingPrompt {
        let invitation = try await control.freshInvitation()
        let prompt = try await service.pairingStart(invitation: invitation)
        try await service.pairingDecide(
            approved: true,
            expectedFingerprint: prompt.fingerprint
        )
        return prompt
    }

    func expectedTranscript() async throws -> [String] {
        let status = try await control.status()
        return status["expected_transcript"] as? [String] ?? []
    }

    func waitForHost(timeout: TimeInterval = 15) async throws -> [HostSummary] {
        try await waitUntil(timeout: timeout) {
            let hosts = try await self.service.hosts()
            return hosts.contains { $0.hostId == self.environment.hostId } ? hosts : nil
        }
    }

    func waitForPendingApproval(timeout: TimeInterval = 15) async throws -> Approval? {
        try await waitUntil(timeout: timeout) {
            try await self.service.approvals(
                hostId: self.environment.hostId,
                sessionId: self.environment.sessionId
            ).first { $0.state == .pending }
        }
    }
}

func waitUntil<T>(
    timeout: TimeInterval,
    interval: Duration = .milliseconds(50),
    _ operation: () async throws -> T?
) async throws -> T {
    let deadline = Date().addingTimeInterval(timeout)
    var lastError: Error?
    while Date() < deadline {
        do {
            if let value = try await operation() { return value }
        } catch {
            lastError = error
        }
        try? await Task.sleep(for: interval)
    }
    if let lastError { throw lastError }
    throw SessionServiceError(.timeout)
}


// MARK: - Base test case

@MainActor
class IntegrationTestCase: XCTestCase {
    private var liveCases: [LiveCase] = []

    override func setUp() async throws {
        continueAfterFailure = false
        if let environment = try? StackEnvironment.process() {
            try? await StackControl(
                baseURL: environment.controlURL,
                token: environment.controlToken
            ).seedEvent("idle")
        }
    }

    override func tearDown() {
        for live in liveCases { live.cleanup() }
        liveCases.removeAll()
    }

    /// Restores the broker from a synchronous teardown block. XCTest may run
    /// teardown synchronously on the main thread after a failure, so the async
    /// control call is bridged with a bounded semaphore instead of an async
    /// teardown block.
    func addBrokerRestoreTeardown(_ live: LiveCase) {
        let control = live.control
        addTeardownBlock {
            let semaphore = DispatchSemaphore(value: 0)
            Task.detached {
                try? await control.startBroker()
                semaphore.signal()
            }
            _ = semaphore.wait(timeout: .now() + 90)
        }
    }

    func environment() throws -> StackEnvironment {
        do {
            return try StackEnvironment.process()
        } catch {
            throw XCTSkip(StackEnvironment.skipReason)
        }
    }

    func makeLive(
        _ environment: StackEnvironment,
        kind: StackServiceKind = .standalone
    ) async throws -> LiveCase {
        let live = try await LiveCase(environment: environment, kind: kind)
        liveCases.append(live)
        return live
    }

    func assertError(
        _ error: Error,
        oneOf codes: [AppErrorCode],
        _ message: String = "unexpected error",
        file: StaticString = #filePath,
        line: UInt = #line
    ) {
        guard let serviceError = error as? SessionServiceError else {
            XCTFail("\(message): expected SessionServiceError, got \(type(of: error))", file: file, line: line)
            return
        }
        XCTAssertTrue(
            codes.contains(serviceError.code),
            "\(message): got \(serviceError.code.rawValue), expected one of \(codes.map(\.rawValue))",
            file: file,
            line: line
        )
    }

    func assertUnpaired(_ service: LiveSessionService, file: StaticString = #filePath, line: UInt = #line) async {
        do {
            let hosts = try await service.hosts()
            XCTFail("expected unpaired state, listed \(hosts.count) hosts", file: file, line: line)
        } catch {
            XCTAssertTrue(
                error is SessionServiceError,
                "expected a typed unpaired error",
                file: file,
                line: line
            )
        }
    }

    /// Removes any queued fixture item so the shared stack starts a case with
    /// no work outstanding. The fixture has no control API for the queue, so
    /// this uses the same Core-scoped mutation the app exposes.
    func drainPendingQueue(_ live: LiveCase) async {
        guard let snapshot = try? await live.service.pendingQueue(
            hostId: live.environment.hostId,
            sessionId: live.environment.sessionId
        ) else { return }
        for item in snapshot.items {
            _ = try? await live.service.updateQueueItem(
                hostId: live.environment.hostId,
                sessionId: live.environment.sessionId,
                itemId: item.itemID,
                action: .remove,
                text: ""
            )
        }
    }

}

// MARK: - AC-01 provenance

extension IntegrationTestCase {
    func testAC01_provenance() async throws {
        let environment = try environment()
        let live = try await makeLive(environment)
        let revision = live.service.coreRevision

        XCTAssertFalse(revision.isEmpty)
        XCTAssertNotNil(
            revision.range(
                of: #"^(git:[0-9a-f]{7,40}(-dirty)?|source:[0-9a-f]{64}) core:[0-9]+\.[0-9]+\.[0-9]+$"#,
                options: .regularExpression
            ),
            "coreRevision does not use the documented provenance format"
        )
        XCTAssertEqual(revision, environment.expectedRevision)
    }
}

// MARK: - AC-02 pairing

extension IntegrationTestCase {
    func testAC02_confirm() async throws {
        let environment = try environment()
        let live = try await makeLive(environment)
        let prompt = try await live.pairFreshInvitation()
        XCTAssertEqual(prompt.hostId, environment.hostId)

        let hosts = try await live.waitForHost()
        XCTAssertTrue(hosts.contains { $0.hostId == environment.hostId && $0.online })

        let sessions = try await live.service.sessions(hostId: environment.hostId)
        XCTAssertTrue(sessions.contains { $0.sessionId == environment.sessionId })
    }

    func testAC02_invalidInvitation() async throws {
        let environment = try environment()
        let live = try await makeLive(environment)
        // Same shape as a real invitation with a bogus one-time token.
        let invitation = try await live.control.freshInvitation()
        guard var components = URLComponents(string: invitation) else {
            return XCTFail("contract invitation is not a URL")
        }
        components.queryItems = components.queryItems?.map { item in
            item.name == "token"
                ? URLQueryItem(name: "token", value: String(repeating: "ab", count: 32))
                : item
        }
        guard let invalid = components.string else {
            return XCTFail("could not build the invalid invitation")
        }

        do {
            let prompt = try await live.service.pairingStart(invitation: invalid)
            try await live.service.pairingDecide(
                approved: true,
                expectedFingerprint: prompt.fingerprint
            )
            XCTFail("an invalid invitation unexpectedly paired")
        } catch {
            assertError(
                error,
                oneOf: [.invalidInvitation, .security, .unavailable, .notPaired, .timeout],
                "invalid invitation"
            )
        }
        await assertUnpaired(live.service)
    }
}

// MARK: - AC-03 rejection

extension IntegrationTestCase {
    func testAC03_decline() async throws {
        let environment = try environment()
        let live = try await makeLive(environment)
        let invitation = try await live.control.freshInvitation()
        _ = try await live.service.pairingStart(invitation: invitation)
        try await live.service.pairingDecide(approved: false, expectedFingerprint: nil)
        await assertUnpaired(live.service)
    }

    func testAC03_fingerprint() async throws {
        let environment = try environment()
        let live = try await makeLive(environment)
        let invitation = try await live.control.freshInvitation()
        let prompt = try await live.service.pairingStart(invitation: invitation)
        do {
            try await live.service.pairingDecide(
                approved: true,
                expectedFingerprint: String(repeating: "00", count: 32)
            )
            XCTFail("a wrong fingerprint unexpectedly paired")
        } catch {
            assertError(error, oneOf: [.fingerprintMismatch, .security], "wrong fingerprint")
        }
        await assertUnpaired(live.service)
    }

    func testAC03_invalidInvitation() async throws {
        let environment = try environment()
        let live = try await makeLive(environment)
        do {
            _ = try await live.service.pairingStart(invitation: "not-an-invitation")
            XCTFail("a malformed invitation unexpectedly produced a prompt")
        } catch {
            assertError(error, oneOf: [.invalidInput], "malformed invitation")
        }
        await assertUnpaired(live.service)
    }
}

// MARK: - AC-04 watch replacement

extension IntegrationTestCase {
}

// MARK: - AC-05 history and recovery

extension IntegrationTestCase {
}

// MARK: - AC-06 send and delivery

extension IntegrationTestCase {
    private func runningCapabilities(_ live: LiveCase) async throws -> SessionCapabilities {
        let target = live.environment
        var capabilities = try await live.service.capabilities(
            hostId: target.hostId, sessionId: target.sessionId
        )
        // The inventory supplies capabilities. The scoped queue read samples
        // running state from the same native turn that will receive delivery.
        try await waitUntil(timeout: 10) {
            let queue = try await live.service.pendingQueue(
                hostId: target.hostId, sessionId: target.sessionId
            )
            return queue.available && queue.running ? true : nil
        }
        capabilities.running = true
        return capabilities
    }

}

// MARK: - AC-08 current approval

extension IntegrationTestCase {
}

// MARK: - AC-09 stale approval

extension IntegrationTestCase {
    func testAC09_changedVersion() async throws {
        let environment = try environment()
        let live = try await makeLive(environment)
        try await live.pairFreshInvitation()
        try await live.control.seedEvent("approval")

        guard let approval = try await live.waitForPendingApproval() else {
            return XCTFail("no pending approval was listed")
        }
        do {
            _ = try await live.service.resolveApproval(
                hostId: environment.hostId,
                sessionId: environment.sessionId,
                approvalId: approval.approvalId,
                version: Int(approval.version) + 1,
                digestHex: approval.digestHex,
                allow: true
            )
            XCTFail("a stale approval version unexpectedly resolved")
        } catch {
            assertError(error, oneOf: [.staleApproval, .conflict], "stale approval version")
        }
        let pending = try await live.service.approvals(
            hostId: environment.hostId,
            sessionId: environment.sessionId
        )
        XCTAssertTrue(
            pending.contains { $0.approvalId == approval.approvalId && $0.state == .pending },
            "the pending approval did not remain after the stale decision"
        )

        // Clean up with the reviewed variant.
        _ = try await live.service.resolveApproval(
            hostId: environment.hostId,
            sessionId: environment.sessionId,
            approvalId: approval.approvalId,
            version: Int(approval.version),
            digestHex: approval.digestHex,
            allow: false
        )
        try await live.control.seedEvent("idle")
    }
}

// MARK: - AC-10 device lifecycle

extension IntegrationTestCase {
    #if DEBUG
    func testDeveloperFixtureRoundTripPreservesLiveState() async throws {
        let environment = try environment()
        let live = try await makeLive(environment)
        _ = try await live.pairFreshInvitation()
        _ = try await live.waitForHost()

        let draft = "fixture isolation draft"
        try await live.service.saveDraft(hostId: environment.hostId, sessionId: environment.sessionId, text: draft)
        let configurationURL = AppStorageLocations.appConfigurationURL(in: live.dataDirectory)
        let preferenceDirectory = live.dataDirectory.appendingPathComponent("ui-preferences")
        try FileManager.default.createDirectory(at: preferenceDirectory, withIntermediateDirectories: true)
        let preferences = PreferencesStore(directory: preferenceDirectory)
        preferences.update {
            $0.paired = true
            $0.lastHostId = environment.hostId
            $0.lastSessionId = environment.sessionId
        }
        let log = AppLog(
            store: AppLogStore(
                directory: live.dataDirectory.appendingPathComponent("ui-log"),
                exportDirectory: live.dataDirectory.appendingPathComponent("ui-log-export")
            ),
            appVersion: "integration"
        )
        let service = try XCTUnwrap(live.service)
        let shell = AppShellModel(
            service: service, preferences: preferences, dataDirectory: live.dataDirectory,
            options: LaunchOptions(), appLog: log
        )
        let appEnvironment = AppEnvironment(
            appVersion: "integration", dataDirectory: live.dataDirectory, scenario: .normal,
            clock: SystemClock(), uuid: { UUID() }, configuration: nil, activeInstance: nil,
            usesFixtures: false, serviceFactory: { _ in service }, preferencesFactory: { _, _ in preferences }
        )
        let previousLog = AppLog.shared
        defer {
            log.close()
            AppLog.install(previousLog)
        }
        AppLog.install(log)
        let runtime = AppRuntime(environment: appEnvironment, legacy: shell, liveLog: log)
        await runtime.start()
        let _: Bool = try await waitUntil(timeout: 30) {
            runtime.legacy.conversation?.draft == draft ? true : nil
        }
        let configuration = try Data(contentsOf: configurationURL)
        let keychainItems = try live.keychain.itemCount()

        let scenario = try XCTUnwrap(ScenarioCatalog.scenario(id: "onboarding.unpaired"))
        let entered = await runtime.apply(scenario)
        XCTAssertTrue(entered)
        XCTAssertEqual(try Data(contentsOf: configurationURL), configuration)
        XCTAssertEqual(try live.keychain.itemCount(), keychainItems)
        let savedDraft = try await service.loadDraft(hostId: environment.hostId, sessionId: environment.sessionId)
        XCTAssertEqual(savedDraft, draft)

        await runtime.exitFixture()
        await runtime.start()
        let _: Bool = try await waitUntil(timeout: 30) {
            guard let conversation = runtime.legacy.conversation,
                  conversation.hostId == environment.hostId,
                  conversation.sessionId == environment.sessionId,
                  conversation.draft == draft else { return nil }
            return true
        }
        let restored = try XCTUnwrap(runtime.legacy.conversation)
        restored.close()
        await restored.closeDraftFlushTask?.value
        runtime.legacy.connectivity.stopMonitoring()
    }
    #endif

    func testAC10_sameDeviceRestart() async throws {
        let environment = try environment()
        let live = try await makeLive(environment)
        try await live.pairFreshInvitation()

        let draft = "integration draft sentinel \(UUID().uuidString)"
        try await live.service.saveDraft(
            hostId: environment.hostId,
            sessionId: environment.sessionId,
            text: draft
        )
        let configPath = live.dataDirectory
            .appendingPathComponent("client/app.toml")
        let manifestPath = try XCTUnwrap(
            FileManager.default.enumerator(
                at: live.dataDirectory,
                includingPropertiesForKeys: nil
            )?
            .compactMap { ($0 as? URL) }
            .first { $0.lastPathComponent == "instance.json" },
            "Core did not materialize an instance manifest"
        )
        if !FileManager.default.fileExists(atPath: configPath.path) {
            let tree = FileManager.default.enumerator(at: live.dataDirectory, includingPropertiesForKeys: nil)?
                .compactMap { ($0 as? URL)?.path }
                .joined(separator: "\n") ?? "empty"
            XCTFail("config document missing; tree:\n\(tree)")
        }
        let selectedConfig = try Data(contentsOf: configPath)
        let instanceIdentity = try Data(contentsOf: manifestPath)
        XCTAssertFalse(FileManager.default.fileExists(
            atPath: live.dataDirectory.appendingPathComponent("core").path
        ))
        let identityItems = try live.keychain.itemCount()
        XCTAssertGreaterThan(identityItems, 0, "the device identity was not stored in Keychain")

        try await live.recreate()
        XCTAssertEqual(try Data(contentsOf: configPath), selectedConfig)
        XCTAssertEqual(try Data(contentsOf: manifestPath), instanceIdentity)
        XCTAssertEqual(try live.keychain.itemCount(), identityItems)
        let hosts = try await live.waitForHost()
        XCTAssertTrue(hosts.contains { $0.hostId == environment.hostId })
        let restored = try await live.service.loadDraft(
            hostId: environment.hostId,
            sessionId: environment.sessionId
        )
        XCTAssertEqual(restored, draft)

        try await live.service.revoke()
        let clearedDraft = try? await live.service.loadDraft(
            hostId: environment.hostId,
            sessionId: environment.sessionId
        )
        XCTAssertNil(clearedDraft ?? nil, "revocation left the draft in place")
        do {
            _ = try await live.service.hosts()
            XCTFail("revoked device still listed hosts")
        } catch {
            assertError(error, oneOf: [.revoked, .notPaired], "revoked hosts")
        }
        // The device identity itself remains; only grants/cache/drafts clear.
        let remainingItems = try live.keychain.itemCount()
        XCTAssertGreaterThan(remainingItems, 0)
    }
}

// MARK: - AC-11 diagnostics

extension IntegrationTestCase {
}

// MARK: - AC-12 Cloud boundary without a live session
//
// A live Staging Cloud/Live Logto and a signed IPHONE are not available from
// this checkout. This case therefore proves only the locally runnable boundary:
// a real Cloud instance over Swift -> UniFFI -> Core never claims a local
// account, and starting the official attempt either returns an authorization
// URL bound to the configured Staging issuer or fails with a typed recoverable
// error. It does not prove a live sign-in or exchange and is not reported as
// one.

extension IntegrationTestCase {
    func testAC12_cloudBoundaryWithoutLiveSession() async throws {
        let environment = try environment()
        let live = try await makeLive(environment, kind: .cloudStaging)

        let initial = try await live.service.cloudStatus()
        XCTAssertNil(initial.account, "a fresh Cloud instance must not claim a signed-in account")
        XCTAssertFalse(initial.logoutPending)
        let signedOut = try await live.service.cloudSignOut()
        XCTAssertTrue(signedOut, "no retained session means no pending sign-out")

        do {
            let attempt = try await live.service.cloudAuthStart()
            XCTAssertEqual(
                attempt.url.host,
                "auth.staging.whalerein.com",
                "the attempt must target the configured Staging issuer"
            )
            XCTAssertFalse(attempt.url.absoluteString.isEmpty)
            await live.service.cloudAuthCancel()
        } catch {
            // Offline or disabled endpoints are a typed, recoverable failure.
            // They must never surface as a signed-in account.
            assertError(
                error,
                oneOf: [.unavailable, .configuration, .internalError, .timeout],
                "Cloud attempt without a live session"
            )
        }

        let after = try await live.service.cloudStatus()
        XCTAssertNil(after.account, "an unexchanged attempt must not create a local account")
    }
}

// MARK: - AC-13 draft scope with equal session IDs on different Hosts
//
// The loopback stack has one fixture Host and session, so cross-Host watch
// switching is covered at the model boundary. Core's draft journal is still a
// real scope store; this case proves it keys by Host and session rather than by
// the session ID alone.

extension IntegrationTestCase {
    func testAC13_draftScopeWithEqualSessionIds() async throws {
        let environment = try environment()
        let live = try await makeLive(environment)
        try await live.pairFreshInvitation()

        let otherHost = "integration-second-host"
        let sharedSession = environment.sessionId
        let hostScoped = "draft for the paired host"
        let otherScoped = "draft for the second host"

        try await live.service.saveDraft(
            hostId: environment.hostId,
            sessionId: sharedSession,
            text: hostScoped
        )
        try await live.service.saveDraft(
            hostId: otherHost,
            sessionId: sharedSession,
            text: otherScoped
        )

        let pairedDraft = try await live.service.loadDraft(
            hostId: environment.hostId,
            sessionId: sharedSession
        )
        let secondDraft = try await live.service.loadDraft(
            hostId: otherHost,
            sessionId: sharedSession
        )
        XCTAssertEqual(pairedDraft, hostScoped)
        XCTAssertEqual(secondDraft, otherScoped, "equal session IDs must not share one draft")

        try await live.service.clearDraft(hostId: otherHost, sessionId: sharedSession)
        let clearedSecond = try await live.service.loadDraft(
            hostId: otherHost,
            sessionId: sharedSession
        )
        let survivingPaired = try await live.service.loadDraft(
            hostId: environment.hostId,
            sessionId: sharedSession
        )
        XCTAssertNil(clearedSecond)
        XCTAssertEqual(survivingPaired, hostScoped, "clearing one Host scope must not clear another")

        try await live.service.clearDraft(hostId: environment.hostId, sessionId: sharedSession)
    }
}

// MARK: - App-state projections used by the stack tests
//
// The integration plan predates the controller cutover. These read-only helpers
// keep its assertions expressed in the same domain values while every value now
// comes from the shared `AppStateBridge`.

@MainActor
extension LiveSessionService {
    private func integrationBridge(hostId: String, sessionId: String) throws -> AppStateBridge {
        guard let bridge = appStateBridge(hostId: hostId, sessionId: sessionId) else {
            throw SessionServiceError(.integrationUnavailable)
        }
        return bridge
    }

    func hosts() async throws -> [HostSummary] {
        let bridge = try integrationBridge(hostId: "", sessionId: "")
        try await bridge.dispatch(.refreshShell)
        return (bridge.shell?.hosts ?? []).map(HostListModel.summary)
    }

    func sessions(hostId: String) async throws -> [SessionSummary] {
        let bridge = try integrationBridge(hostId: hostId, sessionId: "")
        try await bridge.dispatch(.loadSessions(hostId: hostId))
        let list = bridge.sessionList
        guard list?.hostId == hostId else { throw SessionServiceError(.unavailable) }
        return (list?.rows ?? []).map { row in
            SessionSummary(
                sessionId: row.sessionId,
                title: row.title,
                updatedAtUnixMs: row.updatedAtUnixMs,
                cwd: row.cwd,
                running: row.running,
                archived: row.archived,
                agentId: row.instanceId.isEmpty ? nil : row.instanceId
            )
        }
    }

    func approvals(hostId: String, sessionId: String) async throws -> [Approval] {
        let bridge = try integrationBridge(hostId: hostId, sessionId: sessionId)
        try await openIntegrationConversation(bridge, hostId: hostId, sessionId: sessionId)
        return ConversationProjection.approvals(from: bridge.conversation?.approvals ?? [])
    }

    func resolveApproval(
        hostId: String,
        sessionId: String,
        approvalId: String,
        version: Int,
        digestHex: String,
        allow: Bool
    ) async throws -> Approval {
        let bridge = try integrationBridge(hostId: hostId, sessionId: sessionId)
        try await openIntegrationConversation(bridge, hostId: hostId, sessionId: sessionId)
        guard let item = bridge.conversation?.approvals.first(where: {
            $0.approvalId == approvalId
        }) else { throw SessionServiceError(.unavailable) }
        try await bridge.dispatch(
            allow ? .approve(approvalId: approvalId) : .reject(approvalId: approvalId)
        )
        var approval = ConversationProjection.approval(from: item)
        approval.state = allow ? .allowed : .rejected
        return approval
    }

    func pendingQueue(hostId: String, sessionId: String) async throws -> QueueSnapshot {
        let bridge = try integrationBridge(hostId: hostId, sessionId: sessionId)
        try await openIntegrationConversation(bridge, hostId: hostId, sessionId: sessionId)
        guard let queue = bridge.conversation?.queue else {
            return QueueSnapshot(available: false, running: false, items: [])
        }
        return QueueSnapshot(
            available: queue.available,
            running: queue.running,
            items: queue.items.map { item in
                QueueItem(
                    itemID: item.itemId,
                    placement: item.placement,
                    deliveryID: item.deliveryId,
                    blocks: item.text.isEmpty
                        ? item.attachments.map {
                            .attachment(
                                mediaType: $0.mediaType,
                                name: $0.name,
                                size: $0.size,
                                available: $0.available
                            )
                        }
                        : [.text(item.text)],
                    actions: item.actions.compactMap { action in
                        switch action {
                        case .edit: return .edit
                        case .remove: return .remove
                        case .promote: return .promote
                        }
                    }
                )
            }
        )
    }

    func updateQueueItem(
        hostId: String,
        sessionId: String,
        itemId: String,
        action: QueueAction,
        text: String
    ) async throws -> QueueMutation {
        let bridge = try integrationBridge(hostId: hostId, sessionId: sessionId)
        try await bridge.dispatch(
            .queueAction(
                itemId: itemId,
                action: Self.integrationQueueAction(action),
                text: text.isEmpty ? nil : text
            )
        )
        let commandId = bridge.conversation?.command.commandId ?? itemId
        let receipt = CommandReceipt(
            commandId: commandId,
            requestId: commandId,
            status: .confirmed,
            delivery: nil
        )
        return QueueMutation(
            itemID: itemId,
            action: action,
            operation: OperationReceipt(
                operationId: commandId,
                kind: .control,
                scope: OperationScope(
                    instanceId: instanceId,
                    hostId: hostId,
                    sessionId: sessionId
                ),
                status: .confirmed,
                receipt: receipt,
                reply: nil,
                content: nil,
                readError: nil
            )
        )
    }

    func capabilities(hostId: String, sessionId: String) async throws -> SessionCapabilities {
        let bridge = try integrationBridge(hostId: hostId, sessionId: sessionId)
        try await openIntegrationConversation(bridge, hostId: hostId, sessionId: sessionId)
        guard let conversation = bridge.conversation else {
            throw SessionServiceError(.unavailable)
        }
        let composer = conversation.composer
        let choices = conversation.delivery.choices
        return SessionCapabilities(
            running: composer.canInterrupt,
            supportsSteer: choices.contains(.steer),
            supportsQueue: choices.contains(.queue),
            supportsStartIfIdle: choices.contains(.send),
            supportsInterrupt: composer.canInterrupt,
            supportsQueueRead: composer.canReadQueue,
            supportsQueueEdit: composer.canEditQueue,
            supportsQueueRemove: composer.canRemoveQueue,
            supportsQueuePromote: composer.canPromoteQueue,
            supportsAttachments: composer.attachments,
            supportsReasoning: composer.liveText,
            supportsToolActivity: composer.liveText
        )
    }

    private func openIntegrationConversation(
        _ bridge: AppStateBridge,
        hostId: String,
        sessionId: String
    ) async throws {
        if bridge.conversation?.session?.hostId == hostId,
           bridge.conversation?.session?.sessionId == sessionId {
            return
        }
        try await bridge.dispatch(
            .openConversation(session: SessionRef(hostId: hostId, sessionId: sessionId))
        )
    }
}

private extension LiveSessionService {
    static func integrationQueueAction(_ action: QueueAction) -> QueueItemAction {
        switch action {
        case .edit: return .edit
        case .remove: return .remove
        case .promote: return .promote
        }
    }
}
