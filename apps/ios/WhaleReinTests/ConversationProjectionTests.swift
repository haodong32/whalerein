import XCTest
@testable import WhaleRein
import WhaleReinMobile

final class ConversationProjectionTests: XCTestCase {
    func testScenarioSnapshotProjectsMessagesApprovalsAndQuestions() throws {
        let controller = try MobileAppController.scenario(scenarioId: "conversation.idle-ready")
        guard case let .conversation(conversation) = controller.snapshot(scope: .conversation) else {
            return XCTFail("expected a conversation snapshot")
        }

        let messages = ConversationProjection.messages(from: conversation.timeline)
        XCTAssertEqual(messages.count, 2)
        XCTAssertEqual(messages.first?.role, .user)
        XCTAssertTrue(messages.allSatisfy { !$0.blocks.isEmpty })
        XCTAssertEqual(messages.last?.role, .assistant)

        let approvals = ConversationProjection.approvals(from: conversation.approvals)
        XCTAssertEqual(approvals.count, 1)
        let approval = try XCTUnwrap(approvals.first)
        XCTAssertEqual(approval.state, .pending)
        XCTAssertEqual(approval.sessionId, "session-idle")
        XCTAssertFalse(approval.toolName.isEmpty)

        let questions = ConversationProjection.questions(from: conversation.questions)
        XCTAssertEqual(questions.batches.count, 1)
        XCTAssertEqual(questions.batches.first?.questions.count, 1)
        XCTAssertEqual(questions.batches.first?.questions.first?.options.count, 1)
        XCTAssertEqual(questions.freshness, .current)
    }

    func testPreviewProjectionJoinsTextAndReasoningBlocks() {
        let preview = LivePreview(
            attemptId: "attempt-1",
            blocks: [
                PreviewBlock(blockId: "b1", kind: .text, text: "Hel", incomplete: false),
                PreviewBlock(blockId: "b2", kind: .text, text: "lo", incomplete: false),
                PreviewBlock(blockId: "b3", kind: .reasoning, text: "think", incomplete: false),
            ],
            tools: [
                ToolView(
                    callId: "call-1",
                    name: "shell",
                    summary: "ls",
                    state: .running,
                    progress: nil,
                    failureCode: nil
                ),
            ],
            incomplete: false
        )

        let projection = ConversationProjection.preview(from: preview)
        XCTAssertEqual(projection.attemptId, "attempt-1")
        XCTAssertEqual(projection.text, "Hel\nlo")
        XCTAssertEqual(projection.reasoning, "think")
        XCTAssertFalse(projection.incomplete)

        let tools = ConversationProjection.tools(from: preview)
        XCTAssertEqual(tools.count, 1)
        let tool = try! XCTUnwrap(tools.first)
        XCTAssertEqual(tool.state, .running)
        XCTAssertEqual(tool.name, "shell")
    }
}
