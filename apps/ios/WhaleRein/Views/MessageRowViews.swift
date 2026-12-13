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
    @State private var showsSelectText = false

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
            if !fullText.isEmpty {
                Button(L10n.conversationMessageCopy.key) {
                    PlatformPasteboard.setString(fullText)
                }
                Button {
                    showsSelectText = true
                } label: {
                    Label("选择文本", systemImage: "text.cursor")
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
                .navigationTitle("选择文本")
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
                    Task { await bridge.resend(text: fullText) }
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
                            .foregroundStyle(.white)
                            .textSelection(.enabled)
                            .padding(.horizontal, 15)
                            .padding(.vertical, 10)
                            .background(Color.accentColor, in: RoundedRectangle(cornerRadius: 20, style: .continuous))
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
                WorkDisclosure(itemId: item.itemId, bridge: bridge, blocks: workBlocks)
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
    let itemId: String
    let bridge: AppStateBridge
    let blocks: [TimelineBlock]

    private var isExpanded: Binding<Bool> {
        Binding(
            get: { bridge.expandedBlockIds.contains(itemId) },
            set: { newValue in
                if bridge.expandedBlockIds.contains(itemId) != newValue {
                    bridge.toggleBlockExpansion(itemId)
                }
            }
        )
    }

    private var toolCount: Int {
        blocks.filter { if case .tool = $0.payload { return true }; return false }.count
    }

    var body: some View {
        DisclosureGroup(isExpanded: isExpanded) {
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
            Text(verbatim: toolCount > 0
                ? String(format: L10n.conversationWorkingSummary.string, Int64(toolCount))
                : L10n.conversationWorkingThought.string)
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        .accessibilityIdentifier("message.workDisclosure")
    }
}

struct ToolLine: View {
    let callId: String
    let name: String
    let summary: String?
    let state: ToolRunState

    private var iconName: String {
        switch state {
        case .succeeded: "checkmark.circle.fill"
        case .failed: "xmark.circle.fill"
        case .interrupted, .abandoned: "stop.circle"
        case .preparing, .running, .unknown: "circle.dotted"
        }
    }

    private var iconColor: Color {
        switch state {
        case .succeeded: .green
        case .failed: .red
        case .interrupted, .abandoned, .preparing, .running, .unknown: .secondary
        }
    }

    var body: some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: iconName)
                .foregroundStyle(iconColor)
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
