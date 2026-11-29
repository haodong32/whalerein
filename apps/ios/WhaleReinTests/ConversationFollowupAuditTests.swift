import Testing
@testable import WhaleRein

@MainActor
private final class DelayedDraftRestoreService: StubSessionService {
    let restore = SuspendedResponse<String?>()
    private(set) var restoredDraftWrites: [String] = []

    override func loadDraft(hostId: String, sessionId: String) async throws -> String? {
        try await restore.wait()
    }

    override func saveDraft(hostId: String, sessionId: String, text: String) async throws {
        restoredDraftWrites.append(text)
        try await super.saveDraft(hostId: hostId, sessionId: sessionId, text: text)
    }
}

@Suite("Conversation follow-up journeys")
@MainActor
struct ConversationFollowupAuditTests {
    @Test("outgoing status follows the receipt without hiding the message")
    func outgoingStatusFollowsReceipt() async throws {
        let service = StubSessionService()
        let gate = SuspendedResponse<CommandReceipt>()
        service.sendHandler = { _, _, _, _ in try await gate.wait() }
        let model = await makeStartedConversation(service: service)
        model.draft = "Fixture prompt"
        let send = Task { await model.send() }
        await gate.waitUntilStarted()
        let message = try #require(model.messages.first)
        #expect(model.optimisticMessages[message.messageId]?.displayStatus == .sending)
        gate.resume(with: receipt())
        await send.value
        #expect(model.optimisticMessages[message.messageId]?.displayStatus == .sent)
        #expect(model.messages.contains { $0.messageId == message.messageId })
    }

    @Test("send failure keeps the message with a failed status")
    func outgoingFailureRemainsVisible() async throws {
        let service = StubSessionService()
        service.sendHandler = { _, _, _, _ in throw SessionServiceError(.timeout) }
        let model = await makeStartedConversation(service: service)
        model.draft = "Fixture prompt"
        await model.send()
        let message = try #require(model.messages.first)
        #expect(model.optimisticMessages[message.messageId]?.displayStatus == .failed)
        #expect(model.draft == "Fixture prompt")
    }

    @Test("an uncertain outgoing message keeps its state until the original receipt settles")
    func outgoingUncertaintyRemainsDistinct() async throws {
        let service = StubSessionService()
        var uncertain = receipt()
        uncertain.status = .uncertain
        service.sendHandler = { _, _, _, _ in uncertain }
        let model = await makeStartedConversation(service: service)
        model.draft = "Fixture prompt"
        await model.send()
        let message = try #require(model.messages.first)
        #expect(model.optimisticMessages[message.messageId]?.displayStatus == .uncertain)
        var confirmed = uncertain
        confirmed.status = .confirmed
        model.handle(event(.commandStatus(confirmed), sequence: 2))
        #expect(model.optimisticMessages[message.messageId]?.displayStatus == .sent)
    }

    private func event(_ payload: MessageEvent, sequence: Int) -> SessionEventEnvelope {
        SessionEventEnvelope(hostId: "studio-mac", sessionId: "s-001", sequence: sequence, event: payload)
    }

    private func receipt() -> CommandReceipt {
        CommandReceipt(
            commandId: "fixture-command", requestId: "fixture-request", status: .accepted,
            delivery: .queue, deliveryId: "fixture-delivery"
        )
    }

    @Test("an exact read correlates an outgoing bubble with its committed user message")
    func exactHistoryReadReconciles() async {
        let service = HistoryStubService()
        service.sendHandler = { _, _, _, _ in receipt() }
        let model = await makeStartedConversation(service: service)
        model.draft = "Fixture prompt"
        await model.send()
        let committed = ConversationMessage(
            messageId: "fixture-committed", role: .user,
            blocks: [ConversationBlock(blockId: "body", kind: .text, text: "Fixture prompt")],
            createdAtUnixMs: 1, deliveryId: "fixture-delivery"
        )
        service.exactHandler = { _ in committed }
        await model.rereadMessage(MessageReference(
            hostId: "studio-mac", sessionId: "s-001", messageId: committed.messageId,
            sourceLocator: "fixture-locator", projectionId: "fixture-view"
        ))
        #expect(model.messages.map(\.messageId) == [committed.messageId])
    }

    @Test("late delivery metadata on an already visible committed message removes the duplicate",
          arguments: [false, true])
    func replayWithDeliveryIdentityReconciles(replacement: Bool) async {
        let service = StubSessionService()
        service.sendHandler = { _, _, _, _ in receipt() }
        let model = await makeStartedConversation(service: service)
        model.draft = "Fixture prompt"
        await model.send()
        var committed = ConversationMessage(
            messageId: "fixture-committed", role: .user,
            blocks: [ConversationBlock(blockId: "body", kind: .text, text: "Fixture prompt")],
            createdAtUnixMs: 1
        )
        model.handle(event(.message(committed), sequence: 2))
        committed.deliveryId = "fixture-delivery"
        model.handle(event(replacement ? .replace(message: committed) : .message(committed), sequence: 3))
        #expect(model.messages.map(\.messageId) == [committed.messageId])
    }

    @Test("a send accepted before draft restoration finishes leaves the composer empty")
    func sendWhileDraftIsRestoringClearsSubmittedText() async {
        let service = DelayedDraftRestoreService()
        service.sendHandler = { _, _, _, _ in receipt() }
        let model = ConversationModel(
            hostId: "studio-mac", sessionId: "s-001", sessionTitle: "Fixture",
            service: service, connectivity: makeTestConnectivity()
        )
        let opening = Task { await model.start() }
        await service.restore.waitUntilStarted()
        model.handle(event(.historySnapshot(ConversationHistoryPage(
            source: .online, projection: "fixture-view", complete: true,
            messages: [], activities: [], continuation: nil
        ), replacing: true), sequence: 1))
        model.draft = "Fixture prompt"
        #expect(model.canSend)
        await model.send()
        #expect(model.lastSendStatus == .accepted)
        #expect(model.draft.isEmpty)
        service.restore.resume(with: "Older fixture draft")
        await opening.value
        #expect(model.draft.isEmpty)
        #expect(service.restoredDraftWrites.last == "")
    }

    @Test("an edit made during draft restoration is retained and saved", arguments: [false, true])
    func editingWhileDraftIsRestoringPersistsLatestText(cleared: Bool) async {
        let service = DelayedDraftRestoreService()
        let model = ConversationModel(
            hostId: "studio-mac", sessionId: "s-001", sessionTitle: "Fixture",
            service: service, connectivity: makeTestConnectivity()
        )
        let opening = Task { await model.start() }
        await service.restore.waitUntilStarted()
        model.draft = "New fixture draft"
        model.draftChanged()
        if cleared {
            model.draft = ""
            model.draftChanged()
        }
        service.restore.resume(with: "Older fixture draft")
        await opening.value
        let expected = cleared ? "" : "New fixture draft"
        #expect(model.draft == expected)
        #expect(service.restoredDraftWrites.last == expected)
    }
}
