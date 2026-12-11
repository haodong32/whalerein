// Committed message rows, typed blocks (Markdown, reasoning, tool, notice,
// attachment) and live preview rows backed directly by Core snapshots.

import SwiftUI
import WhaleReinMobile

struct MessageRowView: View {
    let bridge: AppStateBridge
    let item: TimelineItem
    let reasoningVisible: Bool
    let hostId: String
    let sessionId: String

    var body: some View {
        VStack(alignment: item.role == .user ? .trailing : .leading, spacing: 6) {
            if item.role == .user {
                userBubble
            } else {
                ForEach(item.blocks) { block in
                    blockView(block)
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: item.role == .user ? .trailing : .leading)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("message.\(item.itemId)")
    }

    private var userText: String {
        item.blocks.compactMap { block -> String? in
            if case .text(let text) = block.payload { return text }
            return nil
        }.joined(separator: "\n")
    }

    private var userBubble: some View {
        VStack(alignment: .trailing, spacing: 4) {
            Text(verbatim: userText)
                .font(.body)
                .foregroundStyle(.white)
                .textSelection(.enabled)
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
                .background(Color.accentColor, in: RoundedRectangle(cornerRadius: 16))
            if item.state == .pending {
                Text(L10nKey.conversationMessageSending.key)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("message.pending.\(item.itemId)")
            } else if item.state == .failed {
                Text(L10nKey.conversationMessageFailed.key)
                    .font(.caption2)
                    .foregroundStyle(.red)
                    .accessibilityIdentifier("message.failed.\(item.itemId)")
            }
        }
    }

    @ViewBuilder
    private func blockView(_ block: TimelineBlock) -> some View {
        switch block.payload {
        case .text(let text):
            MarkdownView(text: text, messageId: item.itemId)
        case .reasoning(let text):
            if reasoningVisible {
                ReasoningBlockView(blockId: block.blockId, text: text)
            }
        case .tool(let callId, let name, let summary, let state, let progress, let failureCode):
            ToolBlockView(
                bridge: bridge,
                blockId: block.blockId,
                callId: callId,
                name: name,
                summary: summary,
                state: state,
                progress: progress,
                failureCode: failureCode
            )
        case .notice(_, _, let summary):
            if let summary, !summary.isEmpty {
                Text(verbatim: summary)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 10))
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
        }
    }
}

struct ReasoningBlockView: View {
    let blockId: String
    let text: String

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Label(L10n.settingsReasoning.key, systemImage: "brain")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            Text(verbatim: text)
                .font(.callout)
                .foregroundStyle(.secondary)
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 10))
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("reasoning.\(blockId)")
    }
}

struct ToolBlockView: View {
    let bridge: AppStateBridge
    let blockId: String
    let callId: String
    let name: String
    let summary: String?
    let state: ToolRunState
    let progress: String?
    let failureCode: String?
    @AccessibilityFocusState private var detailsFocused: Bool

    private var expanded: Bool { bridge.expandedBlockIds.contains(blockId) }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Label {
                    Text(verbatim: name.isEmpty ? L10n.conversationToolResult.string : name)
                        .font(.subheadline.weight(.semibold))
                } icon: {
                    Image(systemName: "wrench.and.screwdriver")
                        .foregroundStyle(.secondary)
                }
                Spacer(minLength: 8)
                Text(Self.stateKey(for: state).key)
                    .font(.caption)
                    .foregroundStyle(state == .failed ? .red : .secondary)
                    .accessibilityIdentifier("tool.state.\(blockId)")
                Button {
                    bridge.toggleBlockExpansion(blockId)
                } label: {
                    Text(expanded ? L10n.conversationHideDetails.key : L10n.conversationShowDetails.key)
                        .font(.caption)
                }
                .glassButtonStyle()
                .controlSize(.small)
                .accessibilityIdentifier("tool.expand.\(blockId)")
            }

            if let failureCode, !failureCode.isEmpty {
                Text(verbatim: failureCode)
                    .font(.caption2.monospaced())
                    .foregroundStyle(.red)
                    .accessibilityIdentifier("tool.failure.\(blockId)")
            }
            if let progress, !progress.isEmpty {
                Text(verbatim: progress)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("tool.progress.\(blockId)")
            }

            if expanded, let summary, !summary.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    Text(verbatim: summary)
                        .font(.system(.footnote, design: .monospaced))
                        .textSelection(.enabled)
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .accessibilityLabel(L10n.conversationToolOutput.key)
                        .accessibilityIdentifier("tool.output.\(blockId)")
                        .accessibilityFocused($detailsFocused)
                        .onAppear { detailsFocused = true }
                }
                .background(Color(.tertiarySystemBackground), in: RoundedRectangle(cornerRadius: 8))
                .accessibilityIdentifier("tool.details.\(blockId)")
            } else if let summary, !summary.isEmpty {
                Text(verbatim: summary)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
                    .truncationMode(.tail)
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 12))
        .accessibilityElement(children: .contain)
    }

    static func stateKey(for state: ToolRunState) -> L10nKey {
        switch state {
        case .preparing: return .conversationToolPreparing
        case .running: return .conversationToolRunning
        case .succeeded: return .conversationToolSucceeded
        case .failed: return .conversationToolFailed
        case .interrupted: return .conversationToolInterrupted
        case .abandoned: return .conversationToolAbandoned
        case .unknown: return .conversationToolUnknown
        }
    }
}

struct LivePreviewRow: View {
    let text: String

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                ProgressView()
                    .controlSize(.small)
                Text(L10n.conversationPreview.key)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
            }
            Text(verbatim: text)
                .font(.body)
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 12))
        .accessibilityIdentifier("conversation.livePreview")
    }
}

struct LiveReasoningPreviewRow: View {
    let text: String

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Label(L10n.settingsReasoning.key, systemImage: "brain")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            Text(verbatim: text)
                .font(.callout)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 10))
        .accessibilityIdentifier("conversation.liveReasoning")
    }
}
