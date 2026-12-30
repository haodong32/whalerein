// Expanded tool-detail review card for ask-tool question prompts.

import SwiftUI
import WhaleReinMobile

struct ToolQuestionReviewCard: View {
    let questions: [ToolQuestion]

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            ForEach(Array(questions.enumerated()), id: \.offset) { qIndex, item in
                if qIndex > 0 { Divider() }
                VStack(alignment: .leading, spacing: 6) {
                    Text(verbatim: item.question)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.primary)
                        .fixedSize(horizontal: false, vertical: true)
                    if !item.options.isEmpty {
                        VStack(alignment: .leading, spacing: 4) {
                            ForEach(Array(item.options.enumerated()), id: \.offset) { _, option in
                                let isSelected = item.selected.contains(option)
                                let symbol = item.multiSelect
                                    ? (isSelected ? "checkmark.square.fill" : "square")
                                    : (isSelected ? "checkmark.circle.fill" : "circle")
                                HStack(alignment: .firstTextBaseline, spacing: 6) {
                                    Image(systemName: symbol)
                                        .font(.system(size: 11, weight: isSelected ? .semibold : .regular))
                                        .foregroundStyle(isSelected ? Color.accentColor : Color(.tertiaryLabel))
                                    Text(verbatim: option)
                                        .font(isSelected ? .caption.weight(.medium) : .caption)
                                        .foregroundStyle(isSelected ? .primary : .secondary)
                                        .fixedSize(horizontal: false, vertical: true)
                                }
                            }
                        }
                    }
                    if let custom = item.custom?.trimmingCharacters(in: .whitespacesAndNewlines),
                       !custom.isEmpty {
                        HStack(alignment: .firstTextBaseline, spacing: 6) {
                            Image(systemName: "text.bubble")
                                .font(.system(size: 10))
                                .foregroundStyle(Color.accentColor)
                            Text(verbatim: custom)
                                .font(.caption)
                                .foregroundStyle(.primary)
                                .textSelection(.enabled)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    } else if item.selected.isEmpty {
                        Text(L10n.conversationQuestionNotSelected.key)
                            .font(.caption2)
                            .foregroundStyle(.tertiary)
                    }
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.horizontal, 10)
        .padding(.vertical, 8)
        .background(
            Color(.tertiarySystemFill),
            in: RoundedRectangle(cornerRadius: 10, style: .continuous)
        )
    }
}
