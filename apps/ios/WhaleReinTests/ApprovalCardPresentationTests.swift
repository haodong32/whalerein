// Approval card summary copy: the collapsed row shows one detail line plus an
// optional second line whose precedence and deduplication live in
// `ApprovalCardPresentation` and are verified here without rendering.

import XCTest
import WhaleReinMobile

@testable import WhaleRein

final class ApprovalCardPresentationTests: XCTestCase {
    private func approval(
        toolName: String = "shell",
        reason: String = "",
        reviewAction: String = "",
        reviewTarget: String = "",
        reviewImpact: String = ""
    ) -> ApprovalItem {
        ApprovalItem(
            approvalId: "approval-1",
            sessionId: "session-1",
            toolName: toolName,
            callId: "call-1",
            reason: reason,
            version: 1,
            expiresAtUnixMs: 0,
            state: "APPROVAL_STATE_PENDING",
            decision: "APPROVAL_DECISION_UNSPECIFIED",
            instanceId: "agent-1",
            reviewAction: reviewAction,
            reviewTarget: reviewTarget,
            reviewImpact: reviewImpact,
            reviewAvailability: "complete",
            actionable: true
        )
    }

    func testPreviewDetailPrefersToolThenActionThenReason() {
        XCTAssertEqual(
            ApprovalCardPresentation.previewDetail(
                for: approval(toolName: "shell", reason: "why", reviewAction: "run")
            ),
            "shell"
        )
        XCTAssertEqual(
            ApprovalCardPresentation.previewDetail(
                for: approval(toolName: "", reason: "why", reviewAction: "run")
            ),
            "run"
        )
        XCTAssertEqual(
            ApprovalCardPresentation.previewDetail(for: approval(toolName: "", reason: "why")),
            "why"
        )
        XCTAssertEqual(
            ApprovalCardPresentation.previewDetail(for: approval(toolName: "", reason: "")),
            L10n.approvalTitle.string
        )
    }

    func testSecondaryPreviewDetailPrefersDistinctReviewTarget() {
        let item = approval(
            toolName: "shell",
            reviewAction: "Run ./repo check ios",
            reviewTarget: "workspace: whalerein"
        )
        XCTAssertEqual(
            ApprovalCardPresentation.secondaryPreviewDetail(for: item),
            "workspace: whalerein"
        )
    }

    func testSecondaryPreviewDetailFallsBackToDistinctReviewAction() {
        // The target duplicates the primary line, so the action is the next
        // distinct fact the collapsed card can show.
        let item = approval(
            toolName: "shell",
            reviewAction: "Run ./repo check ios",
            reviewTarget: "shell"
        )
        XCTAssertEqual(
            ApprovalCardPresentation.secondaryPreviewDetail(for: item),
            "Run ./repo check ios"
        )
    }

    func testSecondaryPreviewDetailSkipsDuplicatesAndEmptyValues() {
        XCTAssertNil(
            ApprovalCardPresentation.secondaryPreviewDetail(
                for: approval(toolName: "shell", reviewAction: "shell", reviewTarget: "shell")
            ),
            "Both candidates duplicate the primary line"
        )
        XCTAssertNil(
            ApprovalCardPresentation.secondaryPreviewDetail(
                for: approval(toolName: "shell", reviewAction: "", reviewTarget: "   ")
            ),
            "Whitespace-only candidates are empty"
        )
        XCTAssertNil(
            ApprovalCardPresentation.secondaryPreviewDetail(
                for: approval(toolName: "", reason: "why", reviewAction: "", reviewTarget: "")
            )
        )
    }

    func testSecondaryPreviewDetailTrimsCandidateWhitespace() {
        let item = approval(toolName: "shell", reviewTarget: "  workspace: whalerein  ")
        XCTAssertEqual(
            ApprovalCardPresentation.secondaryPreviewDetail(for: item),
            "workspace: whalerein"
        )
    }
}
