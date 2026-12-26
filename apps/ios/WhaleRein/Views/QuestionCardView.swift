// Compact Liquid Glass prompt bar and native HIG sheet for pending questions.

import SwiftUI
import WhaleReinMobile

struct QuestionCardView: View {
    let bridge: AppStateBridge
    let batch: AppQuestionBatchView
    var pager: PendingSlotPager? = nil
    var autoPresent: Bool = false
    var onAutoPresentConsumed: (() -> Void)? = nil

    @State private var showsSheet = false
    @State private var draft: QuestionDraft
    @State private var feedback = 0

    init(
        bridge: AppStateBridge,
        batch: AppQuestionBatchView,
        pager: PendingSlotPager? = nil,
        autoPresent: Bool = false,
        onAutoPresentConsumed: (() -> Void)? = nil
    ) {
        self.bridge = bridge
        self.batch = batch
        self.pager = pager
        self.autoPresent = autoPresent
        self.onAutoPresentConsumed = onAutoPresentConsumed
        _draft = State(initialValue: QuestionDraft(guardToken: batch.guardToken))
    }

    private var isSubmitting: Bool {
        bridge.isSubmittingQuestion(batch.batchId)
    }

    private var isLive: Bool {
        bridge.conversation?.availability == .live
    }

    private var hasAnswer: Bool {
        draft.hasAnswer
    }

    private var canSubmit: Bool {
        batch.answerable
            && !batch.contentUnavailable
            && !isSubmitting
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
        }
        .onAppear {
            triggerAutoPresentIfNeeded()
        }
        .onChange(of: autoPresent) { _, _ in
            triggerAutoPresentIfNeeded()
        }
        .onChange(of: batch.guardToken) { _, token in
            draft.reconcile(guardToken: token)
            showsSheet = false
        }
    }

    private func triggerAutoPresentIfNeeded() {
        guard autoPresent, !batch.contentUnavailable else { return }
        showsSheet = true
        onAutoPresentConsumed?()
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
                            .disabled(!isLive || isSubmitting)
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
                let selected = draft.selectedLabels(for: question.id).contains(option.label)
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
                    get: { draft.customAnswer(for: question.id) },
                    set: { draft.setCustom($0, for: question.id) }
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
        draft.toggle(label, for: question)
    }

    private func submit() async {
        // Reconcile immediately before reading the payload so a guard change
        // that arrived with the current body cannot send old selections.
        draft.reconcile(guardToken: batch.guardToken)
        let answers = draft.answers(for: batch)
        await bridge.answerQuestions(batchId: batch.batchId, answers: answers)
        if bridge.conversationActionError == nil {
            showsSheet = false
        }
    }
}
