// Compact Liquid Glass prompt bar and native HIG sheet for pending questions.

import SwiftUI
import WhaleReinMobile

struct QuestionCardView: View {
    let bridge: AppStateBridge
    let batch: AppQuestionBatchView
    var pager: PendingSlotPager? = nil

    @State private var showsSheet = false
    @State private var selections: [String: Set<String>] = [:]
    @State private var customAnswers: [String: String] = [:]
    @State private var feedback = 0

    private var isSubmitting: Bool {
        bridge.submittingQuestionBatchId == batch.batchId
    }

    private var isLive: Bool {
        bridge.conversation?.availability == .live
    }

    private var hasAnswer: Bool {
        batch.questions.contains { question in
            let hasSelection = !(selections[question.id] ?? []).isEmpty
            let hasCustom = !(customAnswers[question.id] ?? "")
                .trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            return hasSelection || hasCustom
        }
    }

    private var canSubmit: Bool {
        batch.answerable
            && !batch.contentUnavailable
            && !isSubmitting
            && bridge.submittingQuestionBatchId == nil
            && isLive
            && hasAnswer
    }

    private var previewTitle: String {
        let header = batch.questions.first?.header?
            .trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let base = header.isEmpty ? L10nKey.questionsTitle.string : header
        if batch.questions.count > 1 {
            return "\(base) · \(batch.questions.count)"
        }
        return base
    }

    private var previewPrompt: String {
        batch.questions.first?.question ?? L10nKey.questionsTitle.string
    }

    var body: some View {
        HStack(spacing: 10) {
            Button {
                showsSheet = true
            } label: {
                HStack(spacing: 10) {
                    Image(systemName: "questionmark.circle.fill")
                        .font(.title3)
                        .foregroundStyle(.tint)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(verbatim: previewTitle)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                        Text(verbatim: previewPrompt)
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(.primary)
                            .lineLimit(1)
                    }
                    Spacer(minLength: 4)
                    if isSubmitting {
                        ProgressView().controlSize(.small)
                    } else if pager == nil {
                        Image(systemName: "chevron.right")
                            .font(.footnote.weight(.semibold))
                            .foregroundStyle(.tertiary)
                    }
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(batch.contentUnavailable)

            if let pager, !isSubmitting {
                PendingSlotPagerControls(pager: pager)
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .liquidGlass(in: RoundedRectangle(cornerRadius: 18, style: .continuous))
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("question.batch.\(batch.batchId)")
        .sensoryFeedback(.success, trigger: feedback)
        .sheet(isPresented: $showsSheet) {
            questionSheet
                .privacyShieldFromEnvironment()
        }
    }

    private var questionSheet: some View {
        NavigationStack {
            List {
                if let errorKey = bridge.conversationActionError {
                    Section {
                        Label(errorKey.key, systemImage: "exclamationmark.triangle.fill")
                            .font(.footnote)
                            .foregroundStyle(.red)
                    }
                } else if !isLive {
                    Section {
                        Label(L10n.conversationWatchEndedHint.key, systemImage: "wifi.slash")
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                }

                if batch.contentUnavailable {
                    Section {
                        Text(L10nKey.questionsUnavailable.key)
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                    }
                } else {
                    ForEach(batch.questions) { question in
                        questionSection(question)
                    }
                    if batch.canCancel {
                        Section {
                            Button(role: .destructive) {
                                feedback += 1
                                Task {
                                    await bridge.cancelQuestion(batchId: batch.batchId)
                                    if bridge.conversationActionError == nil {
                                        showsSheet = false
                                    }
                                }
                            } label: {
                                Text(L10nKey.commonCancel.key)
                                    .frame(maxWidth: .infinity)
                            }
                            .disabled(!isLive || isSubmitting || bridge.submittingQuestionBatchId != nil)
                            .accessibilityIdentifier("question.skip.\(batch.batchId)")
                        }
                    }
                }
            }
            .listStyle(.insetGrouped)
            .navigationTitle(L10nKey.questionsTitle.key)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(L10nKey.commonClose.key) {
                        showsSheet = false
                    }
                    .accessibilityIdentifier("question.cancel.\(batch.batchId)")
                }
                ToolbarItem(placement: .confirmationAction) {
                    if isSubmitting {
                        ProgressView()
                    } else {
                        Button(L10nKey.questionsSubmit.key) {
                            feedback += 1
                            Task { await submit() }
                        }
                        .disabled(!canSubmit)
                        .accessibilityIdentifier("question.submit.\(batch.batchId)")
                    }
                }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }

    @ViewBuilder
    private func questionSection(_ question: AppQuestionItemView) -> some View {
        Section {
            Text(verbatim: question.question)
                .font(.body.weight(.medium))
                .foregroundStyle(.primary)

            ForEach(question.options) { option in
                let selected = selections[question.id, default: []].contains(option.label)
                Button {
                    toggle(option.label, for: question)
                } label: {
                    HStack(spacing: 12) {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(verbatim: option.label)
                                .font(.body)
                                .foregroundStyle(.primary)
                            if let desc = option.description, !desc.isEmpty {
                                Text(verbatim: desc)
                                    .font(.footnote)
                                    .foregroundStyle(.secondary)
                            }
                        }
                        Spacer(minLength: 8)
                        if question.multiSelect {
                            Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                                .font(.title3)
                                .foregroundStyle(selected ? Color.accentColor : Color(.tertiaryLabel))
                        } else if selected {
                            Image(systemName: "checkmark")
                                .font(.body.weight(.semibold))
                                .foregroundStyle(.tint)
                        }
                    }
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
                ),
                axis: .vertical
            )
            .lineLimit(1...4)
            .accessibilityIdentifier("question.custom.\(question.id)")
        } header: {
            if let header = question.header, !header.isEmpty {
                Text(verbatim: header)
            }
        } footer: {
            if let detail = question.detail, !detail.isEmpty {
                Text(verbatim: detail)
            }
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
        await bridge.answerQuestions(batchId: batch.batchId, answers: answers)
        if bridge.conversationActionError == nil {
            showsSheet = false
        }
    }
}
