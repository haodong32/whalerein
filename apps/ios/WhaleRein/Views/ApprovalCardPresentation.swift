// Pure presentation copy for the approval card.
//
// The collapsed card shows one summary line and, when it adds information, a
// second target/action line. Keeping the precedence rules here (instead of in
// the view body) makes the deduplication contract unit-testable and keeps the
// approval sheet's field rendering unchanged.

import Foundation
import WhaleReinMobile

enum ApprovalCardPresentation {
    /// The single-line summary in the collapsed card.
    static func previewDetail(for approval: ApprovalItem) -> String {
        if !approval.toolName.isEmpty { return approval.toolName }
        if !approval.reviewAction.isEmpty { return approval.reviewAction }
        if !approval.reason.isEmpty { return approval.reason }
        return L10n.approvalTitle.string
    }

    /// The optional second summary line.
    ///
    /// Prefers the reviewed target (what the tool will touch), falls back to the
    /// reviewed action (what it will run), and returns `nil` when neither adds
    /// information beyond `previewDetail` so the collapsed card stays compact.
    static func secondaryPreviewDetail(for approval: ApprovalItem) -> String? {
        let primary = previewDetail(for: approval)
        if let target = nonEmpty(approval.reviewTarget), target != primary {
            return target
        }
        if let action = nonEmpty(approval.reviewAction), action != primary {
            return action
        }
        return nil
    }

    private static func nonEmpty(_ value: String) -> String? {
        let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }
}
