// Unified work-step timeline views shared by active turns and folded turn
// disclosures. Expansion state flows in as a plain value snapshot plus an
// anchor-preserving toggle callback from TranscriptCollectionCoordinator.

import SwiftUI
import WhaleReinMobile

/// One visible work step plus the expansion key that identifies it.
struct WorkStep: Identifiable, Equatable {
    let block: TimelineBlock
    let stepId: String

    var id: String { stepId }
}

/// Projects the visible work steps of a message row.
///
/// The view used to number its filtered blocks inline, so hiding Reasoning or
/// prepending older work renumbered the remaining rows and an expanded key
/// could point at a different block. Keys are derived from the stable
/// `blockId` instead; keeping the projection pure makes the rule directly
/// testable.
enum WorkStepProjection {
    static func steps(
        itemId: String,
        precedingWork: [TimelineBlock],
        blocks: [TimelineBlock],
        reasoningVisible: Bool
    ) -> [WorkStep] {
        (precedingWork + blocks).compactMap { block in
            switch block.payload {
            case .reasoning(let text):
                guard reasoningVisible,
                      !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                else { return nil }
                return WorkStep(block: block, stepId: "\(itemId):r:\(block.blockId)")
            case .tool:
                return WorkStep(block: block, stepId: "\(itemId):t:\(block.blockId)")
            default:
                return nil
            }
        }
    }
}

struct ActiveWorkStepRows: View {
    let steps: [WorkStep]
    let bridge: AppStateBridge
    let hostId: String
    let sessionId: String
    var expandedBlockIds: Set<String>? = nil
    var onToggleExpand: ((String) -> Void)? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            ForEach(steps) { step in
                switch step.block.payload {
                case .tool(let callId, let name, let summary, let state, _, _, let output, let questions, let attachments):
                    let stepId = step.stepId
                    ToolLine(
                        callId: callId,
                        name: name,
                        summary: summary,
                        state: state,
                        output: output,
                        questions: questions,
                        attachments: attachments,
                        hostId: hostId,
                        sessionId: sessionId,
                        stepId: stepId,
                        bridge: bridge,
                        isExpandedOverride: expandedBlockIds?.contains(stepId),
                        onToggleExpand: onToggleExpand.map { toggle in { toggle(stepId) } }
                    )
                case .reasoning(let text):
                    let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
                    if !trimmed.isEmpty {
                        HStack(alignment: .firstTextBaseline, spacing: 6) {
                            Image(systemName: "brain")
                                .font(.system(size: 11, weight: .medium))
                                .foregroundStyle(.tertiary)
                                .frame(width: 14, height: 14)
                                .accessibilityHidden(true)
                            Text(verbatim: trimmed)
                                .font(.caption)
                                .foregroundStyle(.tertiary)
                                .lineLimit(2)
                        }
                    }
                default:
                    EmptyView()
                }
            }
        }
    }
}

struct TurnWorkDisclosure: View {
    let itemId: String
    let bridge: AppStateBridge
    let hostId: String
    let sessionId: String
    let steps: [WorkStep]
    var durationText: String? = nil
    var expandedBlockIds: Set<String>? = nil
    var onToggleExpand: ((String) -> Void)? = nil

    private var isExpanded: Bool {
        if let expandedBlockIds {
            return expandedBlockIds.contains(itemId)
        }
        return bridge.expandedBlockIds.contains(itemId)
    }

    private var toolCount: Int {
        steps.filter { if case .tool = $0.block.payload { return true }; return false }.count
    }

    private var labelText: String {
        WorkSummaryFormatter.label(toolCount: toolCount, durationText: durationText)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button {
                if let onToggleExpand {
                    onToggleExpand(itemId)
                } else {
                    bridge.toggleBlockExpansion(itemId)
                }
            } label: {
                HStack(spacing: 4) {
                    Text(verbatim: labelText)
                        .font(.caption.weight(.medium).monospacedDigit())
                        .foregroundStyle(.secondary)
                    Image(systemName: "chevron.right")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(.tertiary)
                        .rotationEffect(.degrees(isExpanded ? 90 : 0))
                    Spacer(minLength: 0)
                }
                .padding(.vertical, 6)
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("message.workDisclosure")

            if isExpanded {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(steps) { step in
                        switch step.block.payload {
                        case .reasoning(let text):
                            let stepId = step.stepId
                            ReasoningStepRow(
                                text: text,
                                stepId: stepId,
                                bridge: bridge,
                                isExpandedOverride: expandedBlockIds?.contains(stepId),
                                onToggleExpand: onToggleExpand.map { toggle in { toggle(stepId) } }
                            )
                        case .tool(let callId, let name, let summary, let state, _, _, let output, let questions, let attachments):
                            let stepId = step.stepId
                            ToolLine(
                                callId: callId,
                                name: name,
                                summary: summary,
                                state: state,
                                output: output,
                                questions: questions,
                                attachments: attachments,
                                hostId: hostId,
                                sessionId: sessionId,
                                stepId: stepId,
                                bridge: bridge,
                                isExpandedOverride: expandedBlockIds?.contains(stepId),
                                onToggleExpand: onToggleExpand.map { toggle in { toggle(stepId) } }
                            )
                        default:
                            EmptyView()
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.leading, 11)
                .padding(.bottom, 2)
                .overlay(alignment: .leading) {
                    RoundedRectangle(cornerRadius: 1, style: .continuous)
                        .fill(Color(.separator).opacity(0.6))
                        .frame(width: 1.5)
                        .padding(.vertical, 2)
                        .accessibilityHidden(true)
                }
                .padding(.leading, 4)
            }
        }
    }
}
/// Reasoning block inside an expanded work disclosure. Matches `ToolLine`'s
/// compact single-line header (`brain` icon + first-line summary + chevron)
/// and expands to show the full chain-of-thought text on tap.
private struct ReasoningStepRow: View {
    let text: String
    let stepId: String
    let bridge: AppStateBridge
    var isExpandedOverride: Bool? = nil
    var onToggleExpand: (() -> Void)? = nil

    private var trimmed: String {
        text.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var previewLine: String {
        trimmed
            .split(whereSeparator: \.isNewline)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .first(where: { !$0.isEmpty }) ?? trimmed
    }

    private var isExpanded: Bool {
        if let isExpandedOverride {
            return isExpandedOverride
        }
        return bridge.expandedBlockIds.contains(stepId)
    }

    private var icon: some View {
        Image(systemName: "brain")
            .font(.system(size: 11, weight: .medium))
            .foregroundStyle(.tertiary)
            .frame(width: 14, height: 14)
            .accessibilityHidden(true)
    }
    var body: some View {
        if !trimmed.isEmpty {
            VStack(alignment: .leading, spacing: 6) {
                Button {
                    if let onToggleExpand {
                        onToggleExpand()
                    } else {
                        bridge.toggleBlockExpansion(stepId)
                    }
                } label: {
                    HStack(alignment: .center, spacing: 6) {
                        icon
                        Text(verbatim: previewLine)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .truncationMode(.tail)
                        Image(systemName: "chevron.right")
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(.tertiary)
                            .rotationEffect(.degrees(isExpanded ? 90 : 0))
                        Spacer(minLength: 0)
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)

                if isExpanded {
                    Text(verbatim: trimmed)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                        .multilineTextAlignment(.leading)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .fixedSize(horizontal: false, vertical: true)
                        .padding(.horizontal, 10)
                        .padding(.vertical, 8)
                        .background(
                            Color(.tertiarySystemFill),
                            in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                        )
                }
            }
        }
    }
}

enum WorkSummaryFormatter {
    static func label(toolCount: Int, durationText: String?) -> String {
        let toolsLabel = toolCount > 0
            ? String.localizedStringWithFormat(L10n.conversationWorkingSummary.string, Int64(toolCount))
            : nil
        let workedLabel = durationText.map {
            String(format: L10n.conversationWorkingWorkedFor.string, $0)
        }
        switch (workedLabel, toolsLabel) {
        case let (worked?, tools?):
            return "\(worked) · \(tools)"
        case let (worked?, nil):
            return worked
        case let (nil, tools?):
            return tools
        case (nil, nil):
            return L10n.conversationWorkingThought.string
        }
    }
}
