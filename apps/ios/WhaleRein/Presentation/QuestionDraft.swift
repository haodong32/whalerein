// Editable question-answer state keyed by Core's opaque batch guard token.

import Foundation
import WhaleReinMobile

/// Selections and custom answers for one question batch. The guard token owns
/// the draft: when the Host replaces the batch with a new guard, every edit
/// from the old guard is discarded instead of being submitted against the new
/// batch.
struct QuestionDraft: Equatable {
    private(set) var guardToken: String
    private(set) var selections: [String: Set<String>] = [:]
    private(set) var customAnswers: [String: String] = [:]

    init(guardToken: String) {
        self.guardToken = guardToken
    }

    /// Discard edits only when the batch guard actually changed. Reapplying
    /// the same token keeps an in-progress review untouched.
    mutating func reconcile(guardToken: String) {
        guard guardToken != self.guardToken else { return }
        self.guardToken = guardToken
        selections.removeAll()
        customAnswers.removeAll()
    }

    mutating func reset() {
        selections.removeAll()
        customAnswers.removeAll()
    }

    var hasAnswer: Bool {
        selections.values.contains { !$0.isEmpty }
            || customAnswers.values.contains {
                !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            }
    }

    /// True when every question in the batch has either a selected option or a
    /// non-empty custom answer, matching the App Server contract enforced by
    /// DSH and OpenCode.
    func isComplete(for batch: AppQuestionBatchView) -> Bool {
        guard !batch.questions.isEmpty else { return false }
        return batch.questions.allSatisfy { question in
            let hasSelection = !(selections[question.id] ?? []).isEmpty
            let hasCustom = !(customAnswers[question.id] ?? "")
                .trimmingCharacters(in: .whitespacesAndNewlines)
                .isEmpty
            return hasSelection || hasCustom
        }
    }

    func selectedLabels(for questionId: String) -> Set<String> {
        selections[questionId] ?? []
    }

    func customAnswer(for questionId: String) -> String {
        customAnswers[questionId] ?? ""
    }

    mutating func toggle(_ label: String, for question: AppQuestionItemView) {
        var current = selections[question.id] ?? []
        if question.multiSelect {
            if current.contains(label) {
                current.remove(label)
            } else {
                current.insert(label)
            }
        } else {
            current = current.contains(label) ? [] : [label]
        }
        selections[question.id] = current
    }

    mutating func setCustom(_ text: String, for questionId: String) {
        customAnswers[questionId] = text
    }

    /// Build the submission payload from the batch currently shown. Callers
    /// reconcile with that batch's guard token first so stale labels from an
    /// older guard cannot leak into the answer list.
    func answers(for batch: AppQuestionBatchView) -> [QuestionAnswerInput] {
        batch.questions.map { question in
            let chosenSet = selections[question.id] ?? []
            let offeredOrder = question.options.map(\.label).filter { chosenSet.contains($0) }
            let extra = chosenSet.subtracting(offeredOrder).sorted()
            let selected = offeredOrder + extra
            let trimmed = (customAnswers[question.id] ?? "")
                .trimmingCharacters(in: .whitespacesAndNewlines)
            return QuestionAnswerInput(
                id: question.id,
                selected: selected,
                custom: trimmed.isEmpty ? nil : trimmed
            )
        }
    }
}
