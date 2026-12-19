// Presentation decisions for an attachment card (availability, failure text,
// preview kind, accessibility/progress), split out of `AttachmentBlockView.swift`
// to stay inside the view-size budget.

import Foundation
import SwiftUI
import WhaleReinMobile

enum AttachmentCardPresentation {
    static func displayName(_ name: String) -> String {
        name.isEmpty ? L10n.conversationAttachment.string : name
    }

    static func isMarkdown(name: String, mediaType: String) -> Bool {
        let ext = URL(fileURLWithPath: name).pathExtension.lowercased()
        if ext == "md" || ext == "markdown" { return true }
        return mediaType.lowercased().contains("markdown")
    }

    static func failureMessage(
        state: TransferState?,
        error: AppError?,
        localError: Bool
    ) -> String? {
        if state == .cancelled {
            return localError ? L10n.conversationAttachmentFailed.string : nil
        }
        if let key = AppStateBridge.attachmentErrorKey(for: error) {
            return key.string
        }
        if localError || state == .failed {
            return L10n.conversationAttachmentFailed.string
        }
        return nil
    }

    static func unavailableMessage(available: Bool, fileExists: Bool) -> String? {
        guard !available || !fileExists else { return nil }
        return L10n.conversationAttachmentUnavailable.string
    }

    static func accessibilityLabel(
        name: String,
        failure: String?,
        unavailable: String?,
        isDownloading: Bool
    ) -> String {
        var parts = [displayName(name)]
        if let failure { parts.append(failure) }
        if let unavailable { parts.append(unavailable) }
        if isDownloading { parts.append(L10n.conversationAttachmentDownloading.string) }
        return parts.joined(separator: ", ")
    }

    static func accessibilityHint(isDownloading: Bool, unavailable: String?) -> String {
        if isDownloading { return L10n.conversationAttachmentCancel.string }
        return unavailable ?? ""
    }

    static func progressValue(received: UInt64, total: UInt64) -> String {
        guard total > 0 else { return "" }
        let fraction = min(max(Double(received) / Double(total), 0), 1)
        return "\(Int((fraction * 100).rounded()))%"
    }
}
