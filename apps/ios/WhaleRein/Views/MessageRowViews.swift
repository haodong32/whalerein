// Committed and live message rows with iMessage-minimal send states.

import SwiftUI
import WhaleReinMobile

struct MessageRowView: View {
    let bridge: AppStateBridge
    let item: TimelineItem
    let reasoningVisible: Bool
    let hostId: String
    let sessionId: String
    var showsTimeDivider: Bool = false
    var isTurnEnd: Bool = false
    var isActiveWorkStep: Bool = false
    var precedingWorkBlocks: [TimelineBlock] = []
    @State private var showsFailure = false
    @State private var showsSelectText = false
    @State private var copied = false

    var body: some View {
        VStack(alignment: item.role == .user ? .trailing : .leading, spacing: 5) {
            if showsTimeDivider, let label = MessageTimestampFormatter.dividerLabel(unixMs: item.authoredAtUnixMs) {
                Text(verbatim: label)
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
                    .frame(maxWidth: .infinity, alignment: .center)
                    .padding(.vertical, 4)
            }
            if item.role == .user {
                userRow
            } else {
                assistantBody
            }
            if item.state == .interrupted {
                Text(L10n.conversationInterrupted.key)
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
                    .padding(item.role == .user ? .trailing : .leading, 6)
            }
        }
        .frame(
            maxWidth: .infinity,
            maxHeight: .infinity,
            alignment: item.role == .user ? .topTrailing : .topLeading
        )
        .contextMenu {
            if !fullText.isEmpty {
                Button(L10n.conversationMessageCopy.key) {
                    PlatformPasteboard.setString(fullText)
                }
                Button {
                    showsSelectText = true
                } label: {
                    Label(L10n.conversationMessageSelectText.key, systemImage: "text.cursor")
                }
            }
        }
        .sheet(isPresented: $showsSelectText) {
            NavigationStack {
                ScrollView {
                    Text(verbatim: fullText)
                        .font(.body)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding()
                }
                .navigationTitle(L10n.conversationMessageSelectText.key)
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .confirmationAction) {
                        Button(L10n.commonDone.key) { showsSelectText = false }
                    }
                }
            }
            .presentationDetents([.medium, .large])
            .privacyShieldFromEnvironment()
        }
        .confirmationDialog(
            item.state == .failed ? L10n.conversationMessageResend.string : L10n.conversationMessageCheck.string,
            isPresented: $showsFailure,
            titleVisibility: .visible
        ) {
            if isUncertain {
                Button(L10n.conversationMessageCheck.key) {
                    Task { await bridge.recoverCurrentSend(operationId: item.operationId) }
                }
                Button(L10n.conversationMessageResendAnyway.key) {
                    Task { await bridge.resend(text: fullText) }
                }
            } else {
                Button(L10n.conversationMessageResend.key) {
                    Task { await bridge.resend(itemId: item.itemId, text: fullText) }
                }
                Button(L10n.conversationMessageEdit.key) {
                    bridge.draftText = fullText
                    Task { await bridge.discardLocalItem(item.itemId) }
                }
                Button(L10n.conversationMessageDelete.key, role: .destructive) {
                    Task { await bridge.discardLocalItem(item.itemId) }
                }
            }
            Button(L10n.commonCancel.key, role: .cancel) {}
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("message.\(item.itemId)")
    }

    private var userAttachments: [TimelineBlock] {
        contentBlocks.filter { if case .attachment = $0.payload { return true }; return false }
    }

    private var userRow: some View {
        VStack(alignment: .trailing, spacing: 6) {
            if !fullText.isEmpty || isUncertain || item.state == .failed {
                HStack(alignment: .bottom, spacing: 6) {
                    Spacer(minLength: 44)
                    if isUncertain {
                        statusButton(symbol: "questionmark.circle.fill", color: .orange)
                    } else if item.state == .failed {
                        statusButton(symbol: "exclamationmark.circle.fill", color: .red)
                    }
                    if !fullText.isEmpty {
                        Text(verbatim: fullText)
                            .font(.body)
                            .foregroundStyle(.primary)
                            .textSelection(.enabled)
                            .padding(.horizontal, 15)
                            .padding(.vertical, 10)
                            .background(
                                Color(.secondarySystemFill),
                                in: RoundedRectangle(cornerRadius: 20, style: .continuous)
                            )
                            .opacity(item.state == .pending && !isUncertain ? 0.65 : 1)
                    }
                }
            }
            ForEach(userAttachments) { block in
                blockView(block)
            }
        }
    }

    private func statusButton(symbol: String, color: Color) -> some View {
        Button {
            showsFailure = true
        } label: {
            Image(systemName: symbol)
                .font(.footnote)
                .foregroundStyle(color)
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(isUncertain
            ? L10n.conversationMessageCheck.key
            : L10n.conversationMessageResend.key))
    }

    private var isUncertain: Bool {
        item.state == .uncertain
    }

    private var fullText: String {
        item.blocks.compactMap { block -> String? in
            if case .text(let text) = block.payload { return text }
            return nil
        }.joined(separator: "\n")
    }

    private var combinedWorkBlocks: [TimelineBlock] {
        (precedingWorkBlocks + item.blocks).filter { block in
            switch block.payload {
            case .reasoning(let text):
                reasoningVisible && !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            case .tool:
                true
            default:
                false
            }
        }
    }

    private var contentBlocks: [TimelineBlock] {
        item.blocks.filter {
            switch $0.payload {
            case .reasoning, .tool: false
            default: true
            }
        }
    }

    private var assistantBody: some View {
        let durationText = isTurnEnd ? MessageTimestampFormatter.durationLabel(durationMs: item.turnDurationMs) : nil
        return VStack(alignment: .leading, spacing: 8) {
            if !combinedWorkBlocks.isEmpty {
                if isActiveWorkStep {
                    ActiveWorkStepRows(
                        itemId: item.itemId,
                        bridge: bridge,
                        blocks: combinedWorkBlocks
                    )
                } else {
                    TurnWorkDisclosure(
                        itemId: item.itemId,
                        bridge: bridge,
                        blocks: combinedWorkBlocks,
                        durationText: durationText
                    )
                }
            } else if let durationText {
                Text(verbatim: String(format: L10n.conversationWorkingWorkedFor.string, durationText))
                    .font(.caption.weight(.medium).monospacedDigit())
                    .foregroundStyle(.secondary)
                    .padding(.vertical, 2)
            }
            ForEach(contentBlocks) { block in
                blockView(block)
            }
            if isTurnEnd {
                turnCompletionFooter
            }
        }
        .frame(maxWidth: .infinity, alignment: .topLeading)
    }

    private var turnCompletionFooter: some View {
        HStack(spacing: 10) {
            if let time = MessageTimestampFormatter.timeOnly(unixMs: item.authoredAtUnixMs) {
                Text(verbatim: time)
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.tertiary)
            }
            if !fullText.isEmpty {
                Button {
                    PlatformPasteboard.setString(fullText)
                    copied = true
                    Task {
                        try? await Task.sleep(for: .seconds(1.5))
                        copied = false
                    }
                } label: {
                    Image(systemName: copied ? "checkmark" : "doc.on.doc")
                        .font(.caption2)
                        .foregroundStyle(copied ? Color.green : Color.secondary)
                        .frame(width: 20, height: 20)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(L10n.conversationMessageCopy.key)
            }
            Spacer(minLength: 0)
        }
        .padding(.top, 2)
        .accessibilityIdentifier("message.turnFooter")
    }

    @ViewBuilder
    private func blockView(_ block: TimelineBlock) -> some View {
        switch block.payload {
        case .text(let text):
            MarkdownView(text: text, messageId: item.itemId)
        case .notice(_, _, let summary):
            if let summary, !summary.isEmpty {
                Text(verbatim: summary)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        case .attachment(let mediaType, let name, let size, let available, let reference):
            AttachmentBlockView(
                bridge: bridge,
                mediaType: mediaType,
                name: name,
                size: size,
                available: available,
                attachmentRef: reference,
                hostId: hostId,
                sessionId: sessionId
            )
        case .reasoning, .tool:
            EmptyView()
        }
    }
}

private struct ActiveWorkStepRows: View {
    let itemId: String
    let bridge: AppStateBridge
    let blocks: [TimelineBlock]

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(Array(blocks.enumerated()), id: \.offset) { index, block in
                switch block.payload {
                case .tool(let callId, let name, let summary, let state, _, _, let output, let questions):
                    ToolLine(
                        callId: callId,
                        name: name,
                        summary: summary,
                        state: state,
                        output: output,
                        questions: questions,
                        stepId: "\(itemId):t:\(index)",
                        bridge: bridge
                    )
                case .reasoning(let text):
                    if !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                        Text(verbatim: text)
                            .font(.caption)
                            .foregroundStyle(.tertiary)
                            .lineLimit(2)
                    }
                default:
                    EmptyView()
                }
            }
        }
    }
}

private struct TurnWorkDisclosure: View {
    let itemId: String
    let bridge: AppStateBridge
    let blocks: [TimelineBlock]
    var durationText: String? = nil

    private var isExpanded: Bool {
        bridge.expandedBlockIds.contains(itemId)
    }

    private var toolCount: Int {
        blocks.filter { if case .tool = $0.payload { return true }; return false }.count
    }

    private var labelText: String {
        let base: String = if toolCount > 0 {
            String(format: L10n.conversationWorkingSummary.string, Int64(toolCount))
        } else {
            L10n.conversationWorkingThought.string
        }
        if let durationText {
            let worked = String(format: L10n.conversationWorkingWorkedFor.string, durationText)
            return "\(base) · \(worked)"
        }
        return base
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Button {
                bridge.toggleBlockExpansion(itemId)
            } label: {
                HStack(spacing: 4) {
                    Text(verbatim: labelText)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.secondary)
                    Image(systemName: "chevron.right")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(.tertiary)
                        .rotationEffect(.degrees(isExpanded ? 90 : 0))
                }
                .padding(.vertical, 2)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("message.workDisclosure")

            if isExpanded {
                VStack(alignment: .leading, spacing: 8) {
                    ForEach(Array(blocks.enumerated()), id: \.offset) { index, block in
                        switch block.payload {
                        case .reasoning(let text):
                            CollapsibleReasoningStep(
                                text: text,
                                stepId: "\(itemId):r:\(index)",
                                bridge: bridge
                            )
                        case .tool(let callId, let name, let summary, let state, _, _, let output, let questions):
                            ToolLine(
                                callId: callId,
                                name: name,
                                summary: summary,
                                state: state,
                                output: output,
                                questions: questions,
                                stepId: "\(itemId):t:\(index)",
                                bridge: bridge
                            )
                        default:
                            EmptyView()
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.leading, 11)
                .overlay(alignment: .leading) {
                    RoundedRectangle(cornerRadius: 1, style: .continuous)
                        .fill(Color(.separator))
                        .frame(width: 1.5)
                        .padding(.vertical, 2)
                        .accessibilityHidden(true)
                }
                .padding(.leading, 4)
            }
        }
    }
}

/// Compact Apple-style reasoning step inside an expanded turn timeline:
/// shows a 2-line preview by default and expands/collapses on tap so long
/// chain-of-thought never floods the conversation stream.
private struct CollapsibleReasoningStep: View {
    let text: String
    let stepId: String
    let bridge: AppStateBridge

    private var trimmed: String {
        text.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var isExpanded: Bool {
        bridge.expandedBlockIds.contains(stepId)
    }

    var body: some View {
        if !trimmed.isEmpty {
            Button {
                bridge.toggleBlockExpansion(stepId)
            } label: {
                VStack(alignment: .leading, spacing: 3) {
                    Text(verbatim: trimmed)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(isExpanded ? nil : 2)
                        .multilineTextAlignment(.leading)
                        .fixedSize(horizontal: false, vertical: true)
                    if trimmed.count > 100 || trimmed.contains("\n") {
                        Text(isExpanded ? L10n.conversationWorkCollapse.key : L10n.conversationWorkExpand.key)
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(.tertiary)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
        }
    }
}

private enum MessageTimestampFormatter {
    private static let timeFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "HH:mm"
        return f
    }()

    private static let monthDayTimeFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateStyle = .short
        f.timeStyle = .short
        return f
    }()

    static func timeOnly(unixMs: Int64) -> String? {
        guard unixMs > 0 else { return nil }
        return timeFormatter.string(from: Date(timeIntervalSince1970: Double(unixMs) / 1000.0))
    }

    static func durationLabel(durationMs: UInt64?) -> String? {
        guard let durationMs, durationMs > 0 else { return nil }
        let totalSeconds = max(1, Int((durationMs + 500) / 1000))
        if totalSeconds < 60 {
            return "\(totalSeconds)s"
        }
        let hours = totalSeconds / 3600
        let minutes = (totalSeconds % 3600) / 60
        let seconds = totalSeconds % 60
        if hours > 0 {
            return minutes == 0 ? "\(hours)h" : "\(hours)h \(minutes)m"
        }
        return seconds == 0 ? "\(minutes)m" : "\(minutes)m \(seconds)s"
    }

    static func dividerLabel(unixMs: Int64) -> String? {
        guard unixMs > 0 else { return nil }
        let date = Date(timeIntervalSince1970: Double(unixMs) / 1000.0)
        if Calendar.current.isDateInToday(date) {
            return timeFormatter.string(from: date)
        }
        return monthDayTimeFormatter.string(from: date)
    }
}

struct ToolLine: View {
    let callId: String
    let name: String
    let summary: String?
    let state: ToolRunState
    var output: String? = nil
    var questions: [ToolQuestion] = []
    var stepId: String? = nil
    var bridge: AppStateBridge? = nil
    @State private var copiedOutput = false

    private var trimmedOutput: String? {
        guard let output else { return nil }
        let trimmed = output.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    private var promptQuestions: [ToolQuestion] {
        questions.filter { !$0.question.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
    }

    private var canExpand: Bool {
        (!promptQuestions.isEmpty || trimmedOutput != nil) && stepId != nil && bridge != nil
    }

    private var isExpanded: Bool {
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
            if canExpand, let stepId, let bridge {
                Button {
                    bridge.toggleBlockExpansion(stepId)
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
                    VStack(alignment: .leading, spacing: 10) {
                        ForEach(Array(promptQuestions.enumerated()), id: \.offset) { qIndex, item in
                            if qIndex > 0 {
                                Divider()
                            }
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
                        in: RoundedRectangle(cornerRadius: 8, style: .continuous)
                    )
                } else if let text = trimmedOutput {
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
                                copiedOutput = true
                                Task {
                                    try? await Task.sleep(for: .seconds(1.5))
                                    copiedOutput = false
                                }
                            } label: {
                                Image(systemName: copiedOutput ? "checkmark" : "doc.on.doc")
                                    .font(.system(size: 10, weight: .medium))
                                    .foregroundStyle(copiedOutput ? Color.green : Color.secondary)
                                    .frame(width: 24, height: 24)
                                    .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 5, style: .continuous))
                                    .contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                            .padding(6)
                            .accessibilityLabel(L10n.conversationMessageCopy.key)
                        }
                        .background(
                            Color(.tertiarySystemFill),
                            in: RoundedRectangle(cornerRadius: 8, style: .continuous)
                        )
                    }
                }
            }
        }
        .accessibilityIdentifier("tool.\(callId)")
    }

    private var isQuestionTool: Bool {
        let lower = name.lowercased()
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
            .padding(.trailing, 34)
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
        let lower = name.lowercased()
        if lower.contains("bash") || lower.contains("command") || lower.contains("shell") || lower.contains("exec") || lower.contains("terminal") {
            return "terminal"
        }
        if lower.contains("todo") || lower.contains("task") {
            return "checklist"
        }
        if lower.contains("question") || lower.contains("ask_user") {
            return "questionmark.bubble"
        }
        if lower.contains("search") || lower.contains("grep") || lower.contains("find") || lower.contains("glob") || lower.contains("web") {
            return "magnifyingglass"
        }
        if lower.contains("edit") || lower.contains("write") || lower.contains("patch") || lower.contains("replace") {
            return "pencil.line"
        }
        if lower.contains("read") || lower.contains("file") || lower.contains("view") || lower.contains("open") {
            return "doc.text"
        }
        if lower.contains("present") || lower.contains("artifact") || lower.contains("image") {
            return "doc.richtext"
        }
        if lower.contains("job") || lower.contains("wait") {
            return "clock"
        }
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
