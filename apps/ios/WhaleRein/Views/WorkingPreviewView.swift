// Live working indicator: one compact status line, optional detail, streaming
// text and a breathing cursor.

import SwiftUI
import WhaleReinMobile

struct WorkingPreviewView: View {
    let bridge: AppStateBridge
    /// Matches the committed transcript's code-wrap default so streamed blocks
    /// do not re-flow when the turn commits.
    var wrapCodeLines: Bool = false
    var onInlineLayoutToggle: (() -> Void)? = nil
    @State private var reasoningExpanded = false

    private var live: LiveReplyState { bridge.live }
    private var isActivelyStreaming: Bool {
        bridge.isConversationRunning
    }
    private var runningTool: ToolView? {
        live.tools.last { $0.state == .running || $0.state == .preparing }
    }
    private var activeToolLabel: String? {
        if let runningTool {
            return runningTool.summary ?? runningTool.name
        }
        return bridge.conversation?.preview.activeToolLabel
    }
    /// Show the top status header only while interrupted, when reasoning needs
    /// its disclosure header, or before any tool row or prose has appeared.
    /// When `live.tools` already renders the active tool row, do not duplicate
    /// its summary line beneath it.
    private var showsStatusHeader: Bool {
        if !isActivelyStreaming && live.incomplete { return true }
        if !live.reasoning.isEmpty && live.text.isEmpty { return true }
        return live.text.isEmpty && runningTool == nil
    }
    private var status: String {
        if !isActivelyStreaming && live.incomplete {
            return L10n.conversationInterrupted.string
        }
        if let activeToolLabel, !activeToolLabel.isEmpty {
            return activeToolLabel
        }
        if !live.reasoning.isEmpty { return L10n.conversationThinking.string }
        return L10n.conversationWorking.string
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if !live.tools.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(live.tools, id: \.callId) { tool in
                        ToolLine(
                            callId: tool.callId,
                            name: tool.name,
                            summary: tool.summary,
                            state: tool.state
                        )
                    }
                }
                .transaction { $0.animation = nil }
            }

            if showsStatusHeader {
                Button {
                    if !live.reasoning.isEmpty {
                        onInlineLayoutToggle?()
                        reasoningExpanded.toggle()
                    }
                } label: {
                    HStack(alignment: .center, spacing: 8) {
                        if isActivelyStreaming {
                            PulsingDot()
                        } else {
                            Circle()
                                .fill(Color(.tertiaryLabel))
                                .frame(width: 7, height: 7)
                                .accessibilityHidden(true)
                        }
                        Text(verbatim: status)
                            .font(.caption.weight(.medium))
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .transaction { $0.animation = nil }
                        if !live.reasoning.isEmpty {
                            Image(systemName: "chevron.right")
                                .font(.caption2)
                                .foregroundStyle(.tertiary)
                                .rotationEffect(.degrees(reasoningExpanded ? 90 : 0))
                        }
                        Spacer(minLength: 0)
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("conversation.working")
            }

            if reasoningExpanded && !live.reasoning.isEmpty {
                Text(verbatim: live.reasoning)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .transaction { $0.animation = nil }
            }

            if !live.text.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    MarkdownView(
                        text: live.text,
                        messageId: "live",
                        isStreaming: isActivelyStreaming,
                        defaultWrapCodeLines: wrapCodeLines,
                        onInlineLayoutToggle: onInlineLayoutToggle
                    )
                    .fixedSize(horizontal: false, vertical: true)
                    .transaction { $0.animation = nil }
                    if isActivelyStreaming {
                        HStack(spacing: 6) {
                            PulsingDot()
                            Spacer(minLength: 0)
                        }
                        .padding(.top, 6)
                    }
                }
            }
        }
        .onChange(of: live.attemptId) { _, _ in
            reasoningExpanded = false
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private struct PulsingDot: View {
    var body: some View {
        PhaseAnimator([false, true]) { dimmed in
            Circle()
                .fill(Color.accentColor)
                .frame(width: 7, height: 7)
                .opacity(dimmed ? 0.25 : 0.9)
                .scaleEffect(dimmed ? 0.85 : 1.05)
        } animation: { _ in
            .easeInOut(duration: 0.7)
        }
        .frame(width: 7, height: 7)
        .accessibilityHidden(true)
    }
}
