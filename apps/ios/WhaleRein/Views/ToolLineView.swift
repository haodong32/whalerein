// Single tool execution row with semantic icon, status indicator, and
// expandable output or question-answer review card.

import SwiftUI
import WhaleReinMobile

struct ToolLine: View {
    let callId: String
    let name: String
    let summary: String?
    let state: ToolRunState
    var output: String? = nil
    var questions: [ToolQuestion] = []
    var stepId: String? = nil
    var bridge: AppStateBridge? = nil
    var isExpandedOverride: Bool? = nil
    var onToggleExpand: (() -> Void)? = nil
    @State private var copyFeedback = CopyFeedback()

    private var trimmedOutput: String? {
        guard let output else { return nil }
        let trimmed = output.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    private var promptQuestions: [ToolQuestion] {
        questions.filter { !$0.question.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
    }

    private var canExpand: Bool {
        let hasDetail = !promptQuestions.isEmpty || trimmedOutput != nil
        return hasDetail && (onToggleExpand != nil || (stepId != nil && bridge != nil))
    }

    private var isExpanded: Bool {
        if let isExpandedOverride {
            return isExpandedOverride
        }
        guard let stepId, let bridge else { return false }
        return bridge.expandedBlockIds.contains(stepId)
    }

    private var displayLabel: String {
        let trimmedName = name.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedSummary = (summary ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        let hasUsefulSummary = !trimmedSummary.isEmpty
            && trimmedSummary.caseInsensitiveCompare(trimmedName) != .orderedSame
        if isQuestionTool {
            let title: String
            switch state {
            case .preparing, .running:
                title = L10n.conversationQuestionWaiting.string
            case .succeeded:
                title = L10n.conversationQuestionAnswered.string
            case .failed, .interrupted, .abandoned, .unknown:
                title = L10n.conversationQuestionCancelled.string
            }
            return hasUsefulSummary ? "\(title) · \(trimmedSummary)" : title
        }
        if hasUsefulSummary {
            return trimmedName.isEmpty ? trimmedSummary : "\(trimmedName) · \(trimmedSummary)"
        }
        return trimmedName.isEmpty
            ? (callId.isEmpty ? L10n.conversationToolFallback.string : callId)
            : trimmedName
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if canExpand {
                Button {
                    if let onToggleExpand {
                        onToggleExpand()
                    } else if let stepId, let bridge {
                        bridge.toggleBlockExpansion(stepId)
                    }
                } label: {
                    headerRow(showChevron: true)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            } else {
                headerRow(showChevron: false)
            }

            if isExpanded {
                if !promptQuestions.isEmpty {
                    questionReviewCard
                } else if let text = trimmedOutput {
                    outputBlock(text)
                }
            }
        }
        .accessibilityIdentifier("tool.\(callId)")
    }

    private var questionReviewCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            ForEach(Array(promptQuestions.enumerated()), id: \.offset) { qIndex, item in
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
        .background(Color(.tertiarySystemFill), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
    }

    @ViewBuilder
    private func outputBlock(_ text: String) -> some View {
        if isQuestionTool {
            let lines = text.split(separator: "\n", omittingEmptySubsequences: true).map(String.init)
            VStack(alignment: .leading, spacing: 4) {
                ForEach(Array(lines.enumerated()), id: \.offset) { _, line in
                    Text(verbatim: line)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.leading, 20)
        } else {
            let needsScroll = text.count > 500 || text.split(separator: "\n", omittingEmptySubsequences: false).count > 10
            ZStack(alignment: .topTrailing) {
                if needsScroll {
                    ScrollView(.vertical) {
                        outputTextView(text)
                    }
                    .frame(height: 180)
                } else {
                    outputTextView(text)
                }

                Button {
                    PlatformPasteboard.setString(text)
                    copyFeedback.markCopied()
                } label: {
                    Image(systemName: copyFeedback.isCopied ? "checkmark" : "doc.on.doc")
                        .font(.system(size: 10, weight: .medium))
                        .foregroundStyle(copyFeedback.isCopied ? Color.green : Color.secondary)
                        .frame(width: 24, height: 24)
                        .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .padding(6)
                .accessibilityLabel(L10n.conversationMessageCopy.key)
            }
            .background(Color(.tertiarySystemFill), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        }
    }

    private var isQuestionTool: Bool {
        Self.isQuestionTool(name: name, hasPromptQuestions: !promptQuestions.isEmpty)
    }

    static func isQuestionTool(name: String, hasPromptQuestions: Bool) -> Bool {
        let lower = name.lowercased()
        if (lower.hasPrefix("mcp:") || lower.hasPrefix("dynamic:") || lower.hasPrefix("collab:"))
            && !hasPromptQuestions
        {
            return false
        }
        return lower.contains("question") || lower.contains("ask_user")
    }

    private func outputTextView(_ text: String) -> some View {
        Text(verbatim: text)
            .font(.caption2.monospaced())
            .foregroundStyle(.secondary)
            .textSelection(.enabled)
            .frame(maxWidth: .infinity, alignment: .leading)
            .fixedSize(horizontal: false, vertical: true)
            .padding(.leading, 10)
            .padding(.trailing, 32)
            .padding(.vertical, 8)
    }

    private func headerRow(showChevron: Bool) -> some View {
        HStack(alignment: .center, spacing: 6) {
            statusIndicator
                .frame(width: 14, height: 14)
            Text(verbatim: displayLabel)
                .font(.caption)
                .foregroundStyle(state == .failed ? Color.red.opacity(0.85) : .secondary)
                .lineLimit(1)
            if showChevron {
                Image(systemName: "chevron.right")
                    .font(.system(size: 9, weight: .semibold))
                    .foregroundStyle(.tertiary)
                    .rotationEffect(.degrees(isExpanded ? 90 : 0))
            }
            Spacer(minLength: 0)
        }
    }

    private var semanticIconName: String {
        Self.semanticIconName(for: name)
    }

    static func semanticIconName(for name: String) -> String {
        let lower = name.lowercased()
        if lower.hasPrefix("collab:") { return "person.2" }
        if lower == "imageview" || lower == "imagegeneration" { return "photo" }
        if lower.contains("bash") || lower.contains("command") || lower.contains("shell") || lower.contains("exec") || lower.contains("terminal") {
            return "terminal"
        }
        if lower.contains("todo") || lower.contains("task") { return "checklist" }
        if lower.contains("question") || lower.contains("ask_user") { return "questionmark.bubble" }
        if lower.contains("search") || lower.contains("grep") || lower.contains("find") || lower.contains("glob") || lower.contains("web") {
            return "magnifyingglass"
        }
        if lower.contains("edit") || lower.contains("write") || lower.contains("patch") || lower.contains("replace") || lower.contains("filechange") {
            return "pencil.line"
        }
        if lower.contains("read") || lower.contains("file") || lower.contains("view") || lower.contains("open") {
            return "doc.text"
        }
        if lower.contains("present") || lower.contains("artifact") || lower.contains("image") {
            return "doc.richtext"
        }
        if lower.contains("job") || lower.contains("wait") { return "clock" }
        return "wrench.and.screwdriver"
    }

    @ViewBuilder
    private var statusIndicator: some View {
        switch state {
        case .preparing, .running:
            ProgressView()
                .controlSize(.mini)
                .scaleEffect(0.75)
        case .succeeded:
            Image(systemName: semanticIconName)
                .font(.system(size: 11, weight: .medium))
                .foregroundStyle(.secondary)
        case .failed:
            Image(systemName: semanticIconName)
                .font(.system(size: 11, weight: .medium))
                .foregroundStyle(Color.red.opacity(0.8))
        case .interrupted, .abandoned, .unknown:
            Image(systemName: semanticIconName)
                .font(.system(size: 11, weight: .medium))
                .foregroundStyle(.tertiary)
        }
    }
}
