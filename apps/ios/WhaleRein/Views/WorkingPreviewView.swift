// Live working indicator: one compact status line, optional detail, streaming
// text and a breathing cursor.

import SwiftUI
import WhaleReinMobile

struct WorkingPreviewView: View {
    let bridge: AppStateBridge
    @State private var expanded = false

    private var live: LiveReplyState { bridge.live }
    private var isActivelyStreaming: Bool {
        bridge.isConversationRunning && !live.incomplete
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
    private var status: String {
        if !isActivelyStreaming && live.incomplete {
            return L10n.conversationInterrupted.string
        }
        if let activeToolLabel, !activeToolLabel.isEmpty {
            return activeToolLabel
        }
        if !live.text.isEmpty { return L10n.conversationResponding.string }
        if !live.reasoning.isEmpty { return L10n.conversationThinking.string }
        return L10n.conversationWorking.string
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Button {
                withAnimation(.snappy(duration: 0.2)) { expanded.toggle() }
            } label: {
                HStack(spacing: 8) {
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
                HStack(alignment: .bottom, spacing: 2) {
                    Text(verbatim: live.text)
                        .font(.body)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                    if isActivelyStreaming {
                        BreathingCursor()
                    }
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private struct PulsingDot: View {
    @State private var dimmed = false

    var body: some View {
        Circle()
            .fill(Color.accentColor)
            .frame(width: 7, height: 7)
            .opacity(dimmed ? 0.25 : 0.9)
            .scaleEffect(dimmed ? 0.85 : 1.05)
            .animation(.easeInOut(duration: 0.7).repeatForever(autoreverses: true), value: dimmed)
            .onAppear { dimmed = true }
            .accessibilityHidden(true)
    }
}

private struct BreathingCursor: View {
    @State private var visible = true

    var body: some View {
        RoundedRectangle(cornerRadius: 1)
            .fill(Color.accentColor)
            .frame(width: 2, height: 15)
            .opacity(visible ? 0.9 : 0.15)
            .animation(.easeInOut(duration: 0.65).repeatForever(autoreverses: true), value: visible)
            .onAppear { visible = false }
            .accessibilityHidden(true)
    }
}
