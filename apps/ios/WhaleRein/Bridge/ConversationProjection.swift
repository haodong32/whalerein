// Maps authoritative Rust conversation snapshots onto the view-facing domain
// values. No policy lives here: ids, ordering, state and content all come from
// `ConversationSnapshot`; this file only renames fields and joins text blocks.

import Foundation
import WhaleReinMobile

struct ConversationPreviewProjection: Equatable, Sendable {
    var attemptId: String?
    var text: String?
    var reasoning: String?
    var incomplete = false
}

enum ConversationProjection {
    // MARK: - Messages

    static func messages(from timeline: [TimelineItem]) -> [ConversationMessage] {
        timeline.map(message(from:))
    }

    static func message(from item: TimelineItem) -> ConversationMessage {
        ConversationMessage(
            messageId: item.itemId,
            role: role(from: item.role),
            blocks: item.blocks.map(block(from:)),
            createdAtUnixMs: item.authoredAtUnixMs,
            deliveryId: item.clientId
        )
    }

    private static func block(from block: TimelineBlock) -> ConversationBlock {
        switch block.payload {
        case let .text(text):
            return ConversationBlock(blockId: block.blockId, kind: .text, text: text)
        case let .reasoning(text):
            return ConversationBlock(blockId: block.blockId, kind: .reasoning, text: text)
        case let .tool(callId, name, summary, state, progress, failureCode):
            let activity = ToolActivity(
                callId: callId,
                name: name,
                summary: summary,
                state: toolState(from: state),
                stages: [],
                progress: progress,
                failureCode: failureCode,
                result: [],
                callMissing: false
            )
            return ConversationBlock(
                blockId: block.blockId,
                kind: .tool,
                text: summary ?? "",
                toolName: name,
                toolActivity: activity
            )
        case let .notice(category, _, summary):
            return ConversationBlock(
                blockId: block.blockId,
                kind: .notice,
                text: summary ?? category
            )
        case let .attachment(mediaType, name, size, available, reference):
            return ConversationBlock(
                blockId: block.blockId,
                kind: .attachment,
                text: name,
                attachment: AttachmentBlock(
                    mediaType: mediaType,
                    name: name,
                    size: Int64(size),
                    available: available,
                    attachmentRef: reference
                )
            )
        }
    }

    private static func role(from role: ItemRole) -> MessageRole {
        switch role {
        case .user: return .user
        case .assistant: return .assistant
        case .tool: return .tool
        case .notice: return .notice
        case .system: return .system
        }
    }

    private static func toolState(from state: ToolRunState) -> ToolState {
        switch state {
        case .preparing: return .preparing
        case .running: return .running
        case .succeeded: return .succeeded
        case .failed: return .failed
        case .interrupted: return .interrupted
        case .abandoned: return .abandoned
        default: return .unknown
        }
    }

    // MARK: - Approvals

    static func approvals(from items: [ApprovalItem]) -> [Approval] {
        items.map(approval(from:))
    }

    static func approval(from item: ApprovalItem) -> Approval {
            let review = ApprovalReviewDetails(
                action: emptyToNil(item.reviewAction),
                target: emptyToNil(item.reviewTarget),
                impact: emptyToNil(item.reviewImpact),
                availability: ApprovalReviewAvailability(
                    bindingLabel: item.reviewAvailability
                )
            )
            return Approval(
                approvalId: item.approvalId,
                sessionId: item.sessionId,
                toolName: item.toolName,
                callId: item.callId,
                reason: item.reason,
                version: item.version,
                expiresAtUnixMs: item.expiresAtUnixMs,
                // Rust validates the exact variant before submitting; the shell
                // never reconstructs a digest.
                digestHex: "",
                state: approvalState(from: item.state),
                review: review.availability == .unavailable && review.action == nil
                    && review.target == nil && review.impact == nil ? nil : review
            )
    }

    private static func approvalState(from value: String) -> ApprovalState {
        // Core exposes the canonical enum spelling, for example
        // `APPROVAL_STATE_UNAVAILABLE`; accept the short fixture spelling too.
        var token = value.lowercased()
        if token.hasPrefix("approval_state_") {
            token.removeFirst("approval_state_".count)
        }
        switch token {
        case "pending": return .pending
        case "allowed", "approved": return .allowed
        case "rejected", "denied": return .rejected
        case "expired": return .expired
        case "changed": return .changed
        case "unavailable": return .unavailable
        case "resolved_elsewhere", "resolved-elsewhere": return .resolvedElsewhere
        default: return .unknown
        }
    }

    // MARK: - Questions

    static func questions(from view: AppQuestionsView) -> QuestionsState {
        QuestionsState(
            freshness: freshness(from: view.freshness),
            stamp: nil,
            batches: view.batches.map(batch(from:)),
            error: view.error == nil ? nil : "unavailable",
            truncatedForDisplay: false,
            batchCount: UInt64(view.batches.count)
        )
    }

    private static func freshness(from value: AppQuestionFreshness) -> QuestionFreshness {
        switch value {
        case .loading: return .loading
        case .current: return .current
        case .stale: return .stale
        case .unavailable: return .unavailable
        case .unsupported: return .unsupported
        }
    }

    private static func batch(from view: AppQuestionBatchView) -> QuestionBatch {
        QuestionBatch(
            sessionID: "",
            batchID: view.batchId,
            sourceEpoch: "",
            version: 0,
            digestHex: "",
            phase: view.phase,
            questions: view.questions.map { question in
                QuestionItem(
                    id: question.id,
                    question: question.question,
                    detail: emptyToNil(question.detail),
                    header: emptyToNil(question.header),
                    options: question.options.map { option in
                        QuestionOption(
                            label: option.label,
                            description: option.description
                        )
                    },
                    multiSelect: question.multiSelect,
                    intent: nil
                )
            },
            answerable: view.answerable,
            contentUnavailable: view.contentUnavailable
        )
    }

    // MARK: - Preview

    static func preview(from view: LivePreview) -> ConversationPreviewProjection {
        var projection = ConversationPreviewProjection(
            attemptId: emptyToNil(view.attemptId)
        )
        projection.incomplete = view.incomplete
        let text = view.blocks
            .filter { $0.kind == .text }
            .map(\.text)
            .joined(separator: "\n")
        let reasoning = view.blocks
            .filter { $0.kind == .reasoning }
            .map(\.text)
            .joined(separator: "\n")
        projection.text = text.isEmpty ? nil : text
        projection.reasoning = reasoning.isEmpty ? nil : reasoning
        return projection
    }

    static func tools(from view: LivePreview) -> [ToolActivity] {
        view.tools.map { tool in
            ToolActivity(
                callId: tool.callId,
                name: tool.name,
                summary: tool.summary,
                state: toolState(from: tool.state),
                stages: [],
                progress: tool.progress,
                failureCode: tool.failureCode,
                result: [],
                callMissing: false
            )
        }
    }

    private static func emptyToNil(_ value: String?) -> String? {
        guard let value, !value.isEmpty else { return nil }
        return value
    }
}
