// Regression tests for question edits across a Host batch guard change.

import XCTest
@testable import WhaleRein
import WhaleReinMobile

@MainActor
final class QuestionDraftTests: XCTestCase {
    private func batch(
        guardToken: String,
        question: String = "Continue?",
        options: [String] = ["Yes", "No"]
    ) -> AppQuestionBatchView {
        AppQuestionBatchView(
            batchId: "batch-1",
            phase: "QUESTION_OPEN",
            answerable: true,
            canCancel: true,
            contentUnavailable: false,
            questions: [
                AppQuestionItemView(
                    id: "q1",
                    question: question,
                    detail: nil,
                    header: "Header",
                    options: options.map { AppQuestionOptionView(label: $0, description: nil) },
                    multiSelect: false
                )
            ],
            guardToken: guardToken
        )
    }

    func testGuardChangeDiscardsEditsForTheSameBatchIdentity() {
        let first = batch(guardToken: "guard-a")
        var draft = QuestionDraft(guardToken: first.guardToken)
        draft.toggle("Yes", for: first.questions[0])
        draft.setCustom("extra detail", for: "q1")
        XCTAssertTrue(draft.hasAnswer)
        XCTAssertEqual(draft.selectedLabels(for: "q1"), ["Yes"])
        XCTAssertEqual(draft.customAnswer(for: "q1"), "extra detail")

        // Reapplying the same guard keeps an in-progress review.
        let unchanged = batch(guardToken: "guard-a")
        draft.reconcile(guardToken: unchanged.guardToken)
        XCTAssertEqual(draft.selectedLabels(for: "q1"), ["Yes"])
        XCTAssertEqual(draft.customAnswer(for: "q1"), "extra detail")

        // The Host replaced the same batch/question ids with a new guard and
        // different content; every old edit must be discarded.
        let replaced = batch(
            guardToken: "guard-b",
            question: "Continue with the updated plan?",
            options: ["Maybe"]
        )
        XCTAssertEqual(replaced.batchId, first.batchId)
        XCTAssertEqual(replaced.questions[0].id, first.questions[0].id)
        XCTAssertNotEqual(
            PendingInputSlotView.questionItemID(batch: replaced),
            PendingInputSlotView.questionItemID(batch: first),
            "a guard change must also change the question row identity"
        )

        draft.reconcile(guardToken: replaced.guardToken)
        XCTAssertFalse(draft.hasAnswer)
        XCTAssertTrue(draft.selectedLabels(for: "q1").isEmpty)
        XCTAssertEqual(draft.customAnswer(for: "q1"), "")

        // Submit uses the current batch/questions after reconciliation.
        let answers = draft.answers(for: replaced)
        XCTAssertEqual(answers.count, 1)
        XCTAssertEqual(answers[0].id, "q1")
        XCTAssertTrue(answers[0].selected.isEmpty)
        XCTAssertNil(answers[0].custom)
    }

    func testSameGuardRowIdentityIsStable() {
        let first = batch(guardToken: "guard-a")
        let same = batch(guardToken: "guard-a")
        XCTAssertEqual(
            PendingInputSlotView.questionItemID(batch: first),
            PendingInputSlotView.questionItemID(batch: same)
        )
    }
}
