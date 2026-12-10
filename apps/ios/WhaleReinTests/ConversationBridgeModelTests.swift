import XCTest
@testable import WhaleRein

@MainActor
extension UnavailableSessionService: AppStateProviding {
    public func appStateBridge(hostId: String, sessionId: String) -> AppStateBridge? {
        try? AppStateBridge.scenario("conversation.idle-ready")
    }
}

/// UI fixtures keep the legacy harness until every scripted scenario is
/// ported; unit tests opt into the shared controller explicitly.
@MainActor
extension FixtureSessionService: AppStateProviding {
    public func appStateBridge(hostId: String, sessionId: String) -> AppStateBridge? {
        guard let data = fixtureBridgeJSON(hostId: hostId, sessionId: sessionId),
              let json = String(data: data, encoding: .utf8) else { return nil }
        return try? AppStateBridge.fixture(json)
    }
}

@MainActor
final class ConversationBridgeModelTests: XCTestCase {
    func testBridgeConversationLoadsSnapshotAndSends() async throws {
        let service = UnavailableSessionService()
        let model = ConversationModel(
            hostId: "host-local",
            sessionId: "session-idle",
            sessionTitle: "Release checklist",
            service: service,
            connectivity: HostConnectivityModel(snapshot: [
                "host-local": HostConnectionSnapshot(
                    hostId: "host-local",
                    state: "connected",
                    code: nil,
                    sinceUnixMs: 0
                ),
            ])
        )
        await model.start()
        for _ in 0..<300 {
            if model.loadState == .loaded { break }
            try await Task.sleep(nanoseconds: 20_000_000)
        }
        XCTAssertEqual(model.loadState, .loaded, "bridge snapshot never arrived")
        XCTAssertEqual(model.messages.count, 2)
        XCTAssertEqual(model.approvals.count, 1)
        XCTAssertEqual(model.questionBatches.count, 1)
        model.draft = "Ship it"
        XCTAssertTrue(model.canSend)
        XCTAssertEqual(Set(model.deliveryModes), Set([.send, .steer, .queue]))
        await model.send()
        for _ in 0..<300 {
            if model.messages.count >= 3 { break }
            try await Task.sleep(nanoseconds: 20_000_000)
        }
        XCTAssertEqual(model.draft, "")
        XCTAssertEqual(model.messages.last?.role, .user)
        XCTAssertTrue(model.messages.last?.plainText.contains("Ship it") ?? false)
        model.close()
    }

    func testBridgeApprovalResolves() async throws {
        let service = UnavailableSessionService()
        let model = ConversationModel(
            hostId: "host-local",
            sessionId: "session-idle",
            sessionTitle: "Release checklist",
            service: service,
            connectivity: HostConnectivityModel(snapshot: [
                "host-local": HostConnectionSnapshot(
                    hostId: "host-local",
                    state: "connected",
                    code: nil,
                    sinceUnixMs: 0
                ),
            ])
        )
        await model.start()
        for _ in 0..<300 {
            if model.loadState == .loaded { break }
            try await Task.sleep(nanoseconds: 20_000_000)
        }
        let approval = try XCTUnwrap(model.approvals.first)
        await model.resolveApproval(approval, allow: true)
        for _ in 0..<300 {
            if model.approvals.first?.state != .pending { break }
            try await Task.sleep(nanoseconds: 20_000_000)
        }
        XCTAssertEqual(model.approvals.first?.state, .allowed)
        model.close()
    }

    func testFixtureServiceDrivesTheSharedBridge() async throws {
        var options = testLaunchOptions(["-ui-fixtures"])
        options.replyWithoutUserEcho = true
        let service = FixtureSessionService(
            options: options,
            draftStore: InMemoryDraftStore(),
            initiallyPaired: true
        )
        let model = ConversationModel(
            hostId: "studio-mac",
            sessionId: "s-001",
            sessionTitle: "Release checklist",
            service: service,
            connectivity: HostConnectivityModel(snapshot: [
                "studio-mac": HostConnectionSnapshot(
                    hostId: "studio-mac",
                    state: "connected",
                    code: nil,
                    sinceUnixMs: 0
                ),
            ])
        )
        await model.start()
        for _ in 0..<300 {
            if model.loadState == .loaded { break }
            try await Task.sleep(nanoseconds: 20_000_000)
        }
        XCTAssertTrue(model.loadState == .loaded, "fixture bridge never loaded")
        XCTAssertEqual(model.messages.count, FixtureCatalog.transcriptCount)

        model.draft = "Fixture prompt"
        await model.send()
        for _ in 0..<500 {
            if model.messages.contains(where: { $0.plainText == "Completed fixture reply" }) { break }
            try await Task.sleep(nanoseconds: 20_000_000)
        }
        XCTAssertTrue(
            model.messages.contains(where: { $0.plainText == "Completed fixture reply" }),
            "fixture reply never arrived"
        )
        model.close()
    }
}
