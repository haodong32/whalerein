// Committed and live message rows with iMessage-minimal send states.

import SwiftUI
import WhaleReinMobile

struct MessageRowView: View {
    let bridge: AppStateBridge
    let item: TimelineItem
    let reasoningVisible: Bool
    let hostId: String
    let sessionId: String
    @State private var showsFailure = false

    var body: some View {
        VStack(alignment: item.role == .user ? .trailing : .leading, spacing: 5) {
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
        .frame(maxWidth: .infinity, alignment: item.role == .user ? .trailing : .leading)
        .contextMenu {
            Button(L10n.conversationMessageCopy.key) {
                PlatformPasteboard.setString(fullText)
            }
        }
        .confirmationDialog(
            item.state == .failed ? L10n.conversationMessageResend.string : L10n.conversationMessageCheck.string,
            isPresented: $showsFailure,
            titleVisibility: .visible
        ) {
            if isUncertain {
                Button(L10n.conversationMessageCheck.key) {
                    Task { await bridge.recoverCurrentSend() }
                }
                Button(L10n.conversationMessageResendAnyway.key) {
                    Task { await bridge.resend(text: fullText) }
                }
            } else {
                Button(L10n.conversationMessageResend.key) {
                    Task { await bridge.resend(text: fullText) }
                }
                Button(L10n.conversationMessageEdit.key) {
                    bridge.draftText = fullText
                }
                Button(L10n.conversationMessageDelete.key, role: .destructive) {
                    bridge.discardLocalItem(item.itemId)
                }
            }
            Button(L10n.commonCancel.key, role: .cancel) {}
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("message.\(item.itemId)")
    }

    private var userRow: some View {
        HStack(alignment: .bottom, spacing: 6) {
            if isUncertain {
                statusButton(symbol: "questionmark.circle.fill", color: .orange)
            } else if item.state == .failed {
                statusButton(symbol: "exclamationmark.circle.fill", color: .red)
            }
            Text(verbatim: fullText)
                .font(.body)
                .foregroundStyle(.white)
                .textSelection(.enabled)
                .padding(.horizontal, 14)
                .padding(.vertical, 9)
                .background(Color.accentColor, in: RoundedRectangle(cornerRadius: 18))
                .opacity(item.state == .pending && !isUncertain ? 0.65 : 1)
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
        item.state == .pending && bridge.conversation?.command.status == .uncertain
    }

    private var fullText: String {
        item.blocks.compactMap { block -> String? in
            if case .text(let text) = block.payload { return text }
            return nil
        }.joined(separator: "\n")
    }

    private var workBlocks: [TimelineBlock] {
        item.blocks.filter {
            switch $0.payload {
            case .reasoning, .tool: true
            default: false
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
        VStack(alignment: .leading, spacing: 8) {
            if reasoningVisible && !workBlocks.isEmpty {
                WorkDisclosure(blocks: workBlocks)
            }
            ForEach(contentBlocks) { block in
                blockView(block)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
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

private struct WorkDisclosure: View {
    let blocks: [TimelineBlock]
    @State private var expanded = false

    private var toolCount: Int {
        blocks.filter { if case .tool = $0.payload { return true }; return false }.count
    }

    var body: some View {
        DisclosureGroup(isExpanded: $expanded) {
            VStack(alignment: .leading, spacing: 8) {
                ForEach(blocks) { block in
                    switch block.payload {
                    case .reasoning(let text):
                        Text(verbatim: text)
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .textSelection(.enabled)
                    case .tool(let callId, let name, let summary, let state, _, _):
                        ToolLine(callId: callId, name: name, summary: summary, state: state)
                    default:
                        EmptyView()
                    }
                }
            }
            .padding(.top, 6)
        } label: {
            Text(verbatim: String(format: L10n.conversationWorkingSummary.string, Int64(toolCount)))
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        .accessibilityIdentifier("message.workDisclosure")
    }
}

private struct ToolLine: View {
    let callId: String
    let name: String
    let summary: String?
    let state: ToolRunState

    var body: some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: state == .succeeded ? "checkmark.circle.fill" : "circle.dotted")
                .foregroundStyle(state == .failed ? Color.red : state == .succeeded ? Color.green : Color.secondary)
            VStack(alignment: .leading, spacing: 1) {
                Text(verbatim: name.isEmpty ? callId : name)
                    .font(.caption.weight(.medium))
                if let summary, !summary.isEmpty {
                    Text(verbatim: summary)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                }
            }
        }
    }
}

struct WorkingPreviewView: View {
    let bridge: AppStateBridge
    @State private var expanded = false

    private var live: LiveReplyState { bridge.live }
    private var runningTool: ToolView? {
        live.tools.last { $0.state == .running || $0.state == .preparing }
    }
    private var status: String {
        if let runningTool {
            return runningTool.summary ?? runningTool.name
        }
        if !live.text.isEmpty { return L10n.conversationThinking.string }
        return L10n.conversationThinking.string
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Button {
                withAnimation(.snappy(duration: 0.2)) { expanded.toggle() }
            } label: {
                HStack(spacing: 8) {
                    Circle()
                        .fill(Color.accentColor)
                        .frame(width: 7, height: 7)
                        .opacity(0.75)
                    Text(verbatim: status)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                    if !live.tools.isEmpty || !live.reasoning.isEmpty {
                        Image(systemName: "chevron.right")
                            .font(.caption2)
                            .foregroundStyle(.tertiary)
                            .rotationEffect(.degrees(expanded ? 90 : 0))
                    }
                    Spacer(minLength: 0)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("conversation.working")

            if expanded {
                ForEach(live.tools, id: \.callId) { tool in
                    ToolLine(
                        callId: tool.callId,
                        name: tool.name,
                        summary: tool.summary,
                        state: tool.state
                    )
                }
                if !live.reasoning.isEmpty {
                    Text(verbatim: live.reasoning)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
            }
            if !live.text.isEmpty {
                Text(verbatim: live.text)
                    .font(.body)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}