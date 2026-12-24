// Stack-backed Integration tests exercising the Swift -> UniFFI -> Rust Core
// path through AppStateBridge against the loopback stack started by
// `tools/ios-stack/ios_stack.py`.

import Foundation
import XCTest
import WhaleReinMobile
@testable import WhaleRein

struct StackUnavailable: Error {
    let reason: String
}

struct StackEnvironment {
    let accessURL: URL
    let wsURL: String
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
            wsURL: try require("WHALEREIN_IOS_STACK_WS_URL"),
            invitation: try require("WHALEREIN_IOS_STACK_INVITATION_URI"),
            hostId: try require("WHALEREIN_IOS_STACK_HOST_ID"),
            sessionId: try require("WHALEREIN_IOS_STACK_SESSION_ID"),
            controlURL: control,
            controlToken: try require("WHALEREIN_IOS_STACK_CONTROL_TOKEN"),
            expectedRevision: try require("WHALEREIN_IOS_STACK_EXPECTED_REVISION"),
            teardownMarker: try require("WHALEREIN_IOS_STACK_TEARDOWN_MARKER")
        )
    }
}

struct StackControl {
    let baseURL: URL
    let token: String

    func freshInvitation() async throws -> String {
        let data = try await get("/v1/invitation?refresh=1")
        let decoded = try JSONDecoder().decode(InvitationResponse.self, from: data)
        return decoded.data.invitationURI
    }

    private func get(_ path: String) async throws -> Data {
        guard let url = URL(string: path, relativeTo: baseURL) else {
            throw StackUnavailable(reason: "invalid control path")
        }
        var request = URLRequest(url: url)
        request.httpMethod = "GET"
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        let (data, response) = try await URLSession.shared.data(for: request)
        guard let http = response as? HTTPURLResponse, (200..<300).contains(http.statusCode) else {
            throw StackUnavailable(reason: "control \(path) failed")
        }
        return data
    }

    private struct InvitationResponse: Decodable {
        struct Payload: Decodable {
            let invitationURI: String

            enum CodingKeys: String, CodingKey {
                case invitationURI = "invitation_uri"
            }
        }

        let data: Payload
    }
}

@MainActor
final class LiveCase {
    let environment: StackEnvironment
    let control: StackControl
    let keychainService: String
    let keychain: KeychainSecretStore
    let dataDirectory: URL
    var bridge: AppStateBridge!

    init(environment: StackEnvironment) async throws {
        self.environment = environment
        self.control = StackControl(baseURL: environment.controlURL, token: environment.controlToken)
        let identifier = UUID().uuidString.lowercased()
        self.keychainService = "\(AppStorageLocations.keychainService).integration.\(identifier)"
        self.keychain = KeychainSecretStore(service: keychainService)
        self.dataDirectory = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinIntegration-\(identifier)", isDirectory: true)
        try FileManager.default.createDirectory(at: dataDirectory, withIntermediateDirectories: true)
        self.bridge = try await makeBridge()
    }

    func makeBridge() async throws -> AppStateBridge {
        let document = AppStorageLocations.appConfigurationURL(in: dataDirectory)
        let store = try AppConfigurationStore(documentPath: document.path)
        let standalone = AppInstanceInput(
            id: "standalone",
            service: .standalone,
            environment: nil,
            dataDirectory: "instances/standalone/data",
            standaloneCAPEM: nil
        )
        _ = try store.save(standalone)
        _ = try store.activate(id: "standalone")
        let instance = store.activeInstance
        let storeRef = keychain
        return try await AppStateBridge.open(configPath: instance.configPath) {
            storeRef
        }
    }

    func pairFreshInvitation() async throws {
        let uri = try await control.freshInvitation()
        try await bridge.submitPairing(uri: uri)
        let prompt = try await awaitPairingPrompt()
        await bridge.decidePairing(approved: true, expectedFingerprint: prompt.fingerprint)
        _ = try await awaitPairingOutcome()
    }

    /// Core owns the attempt, so the integration test polls the real projection
    /// like the app's runtime reconciliation does.
    private func awaitPairingPrompt() async throws -> WhaleReinMobile.AppPairingPrompt {
        for _ in 0..<600 {
            if let prompt = bridge.shell?.pairing.prompt { return prompt }
            try await Task.sleep(for: .milliseconds(20))
        }
        throw SessionServiceError(.timeout)
    }

    private func awaitPairingOutcome() async throws -> AppPairingOutcome {
        for _ in 0..<6_000 {
            if let outcome = bridge.shell?.pairing.outcome { return outcome }
            try await Task.sleep(for: .milliseconds(20))
        }
        throw SessionServiceError(.timeout)
    }

    func cleanup() {
        bridge?.closeConversation()
        bridge?.stopHostMonitor()
        bridge = nil
        try? FileManager.default.removeItem(at: dataDirectory)
    }
}

@MainActor
final class IntegrationTests: XCTestCase {
    private func environment() throws -> StackEnvironment {
        do {
            return try StackEnvironment.process()
        } catch let error as StackUnavailable {
            throw XCTSkip("loopback stack unavailable: \(error.reason)")
        }
    }

    func testPairListAndOpenConversation() async throws {
        let env = try environment()
        let live = try await LiveCase(environment: env)
        defer { live.cleanup() }
        try await live.pairFreshInvitation()

        await live.bridge.loadSessions(hostId: env.hostId)
        XCTAssertEqual(live.bridge.sessionList?.displayState, .content)
        XCTAssertTrue(live.bridge.sessionRows.contains(where: { $0.sessionId == env.sessionId }))

        await live.bridge.openConversation(hostId: env.hostId, sessionId: env.sessionId, title: "Integration")
        // Opening dispatches the command; the live watch snapshot that marks the
        // conversation ready arrives asynchronously after the open returns.
        for _ in 0..<100 {
            if live.bridge.conversation?.status == .ready { break }
            try await Task.sleep(for: .milliseconds(100))
        }
        XCTAssertEqual(live.bridge.conversation?.status, .ready)
    }

    func testDiagnosticsCaptureOnLiveBridge() async throws {
        let env = try environment()
        let live = try await LiveCase(environment: env)
        defer { live.cleanup() }
        let capture = try await live.bridge.diagnosticsCapture(refresh: true, appVersion: "0.1.0-integration")
        XCTAssertFalse(capture.text.isEmpty)
        XCTAssertFalse(capture.bytes.isEmpty)
    }

    func testSameDeviceRestartPersistsDraft() async throws {
        let env = try environment()
        let live = try await LiveCase(environment: env)
        defer { live.cleanup() }
        try await live.pairFreshInvitation()

        let ref = SessionRef(hostId: env.hostId, sessionId: env.sessionId)
        let draft = "integration draft \(UUID().uuidString)"
        try await live.bridge.dispatch(.saveDraft(session: ref, text: draft))

        let reopened = try await live.makeBridge()
        let loaded = try reopened.readDraft(hostId: env.hostId, sessionId: env.sessionId)
        XCTAssertEqual(loaded, draft)
    }
}
