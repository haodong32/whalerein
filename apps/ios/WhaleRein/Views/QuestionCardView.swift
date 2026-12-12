// Question batch card backed directly by Core's AppQuestionBatchView snapshot.

import SwiftUI
import WhaleReinMobile

struct QuestionCardView: View {
    let bridge: AppStateBridge
    let batch: AppQuestionBatchView
    var pager: PendingSlotPager? = nil

    @State private var selections: [String: Set<String>] = [:]
    @State private var customAnswers: [String: String] = [:]
    @State private var feedback = 0

    private var isSubmitting: Bool {
        bridge.submittingQuestionBatchId == batch.batchId
    }

    private var canSubmit: Bool {
        batch.answerable
            && !batch.contentUnavailable
            && !isSubmitting
            && bridge.submittingQuestionBatchId == nil
            && bridge.conversation?.availability == .live
            && bridge.conversation?.watch.ended != true
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 8) {
                Label(L10nKey.questionsTitle.key, systemImage: "questionmark.circle.fill")
                    .font(.subheadline.weight(.semibold))
                Spacer(minLength: 4)
                if isSubmitting {
                    ProgressView().controlSize(.small)
                } else if let pager {
                    PendingSlotPagerControls(pager: pager)
                }
            }

            if batch.contentUnavailable {
                Text(L10nKey.questionsUnavailable.key)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(batch.questions) { question in
                    questionSection(question)
                }

                Button {
                    feedback += 1
                    Task { await submit() }
                } label: {
                    Text(L10nKey.questionsSubmit.key)
                        .font(.subheadline.weight(.semibold))
                        .frame(maxWidth: .infinity)
                }
                .glassButtonStyle(prominent: true)
                .disabled(!canSubmit)
                .accessibilityIdentifier("question.submit.\(batch.batchId)")
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            Color(.secondarySystemGroupedBackground),
            in: RoundedRectangle(cornerRadius: 20, style: .continuous)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 20, style: .continuous)
                .stroke(Color(.separator).opacity(0.35), lineWidth: 0.5)
        )
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("question.batch.\(batch.batchId)")
        .sensoryFeedback(.success, trigger: feedback)
    }

    @ViewBuilder
    private func questionSection(_ question: AppQuestionItemView) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            if let header = question.header, !header.isEmpty {
                Text(verbatim: header)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
            }
            Text(verbatim: question.question)
                .font(.subheadline)
            if let detail = question.detail, !detail.isEmpty {
                Text(verbatim: detail)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            ForEach(question.options) { option in
                let selected = selections[question.id, default: []].contains(option.label)
                Button {
                    toggle(option.label, for: question)
                } label: {
                    HStack(spacing: 10) {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(verbatim: option.label)
                                .font(.subheadline)
                                .foregroundStyle(.primary)
                            if let desc = option.description, !desc.isEmpty {
                                Text(verbatim: desc)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                        Spacer(minLength: 8)
                        if selected {
                            Image(systemName: "checkmark")
                                .font(.footnote.weight(.semibold))
                                .foregroundStyle(.tint)
                        }
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 9)
                    .background(
                        selected ? Color.accentColor.opacity(0.12) : Color(.tertiarySystemFill),
                        in: RoundedRectangle(cornerRadius: 12, style: .continuous)
                    )
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("question.option.\(question.id).\(option.label)")
            }
            TextField(
                L10nKey.questionsCustomPlaceholder.key,
                text: Binding(
                    get: { customAnswers[question.id] ?? "" },
                    set: { customAnswers[question.id] = $0 }
                )
            )
            .textFieldStyle(.plain)
            .font(.subheadline)
            .padding(.horizontal, 12)
            .padding(.vertical, 9)
            .background(Color(.tertiarySystemFill), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
            .accessibilityIdentifier("question.custom.\(question.id)")
        }
    }

    private func toggle(_ label: String, for question: AppQuestionItemView) {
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

    private func submit() async {
        let answers = batch.questions.map { question -> QuestionAnswerInput in
            let selected = Array(selections[question.id] ?? []).sorted()
            let trimmed = (customAnswers[question.id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            return QuestionAnswerInput(
                id: question.id,
                selected: selected,
                custom: trimmed.isEmpty ? nil : trimmed
            )
        }
        await bridge.answerQuestions(batchId: batch.batchId, answers: answers)
    }
}
