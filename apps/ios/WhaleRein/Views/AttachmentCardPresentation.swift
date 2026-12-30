// Presentation decisions for an attachment card (availability, failure text,
// preview kind, accessibility/progress), split out of `AttachmentBlockView.swift`
// to stay inside the view-size budget.

import Foundation
import SwiftUI
import WhaleReinMobile

/// What a tap on an attachment card should do for its current local/source
/// state. Nil means the card is unavailable and must stay disabled.
enum AttachmentCardAction: Equatable {
    case cancelDownload
    case openLocalCopy
    case download
    case redownloadMissingLocalCopy
}

enum AttachmentCardPresentation {
    static func displayName(_ name: String) -> String {
        name.isEmpty ? L10n.conversationAttachment.string : name
    }

    static func isImage(mediaType: String) -> Bool {
        InlineImageAttachmentSupport.isImage(mediaType: mediaType)
    }

    /// Text-like media types open in the in-app text sheet instead of Quick
    /// Look. The extension list covers source and log files that Source Agents
    /// report with a generic media type.
    static func isText(name: String, mediaType: String) -> Bool {
        if mediaType.hasPrefix("text/") || mediaType.contains("json") || mediaType.contains("xml") {
            return true
        }
        let extensionName = URL(fileURLWithPath: name).pathExtension.lowercased()
        return [
            "md", "markdown", "rs", "swift", "ts", "tsx", "js", "py", "go", "json",
            "toml", "yaml", "yml", "log", "txt", "sh", "sql", "diff",
        ].contains(extensionName)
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

    static func unavailableMessage(
        available: Bool,
        localVerified: Bool,
        localFileExists: Bool
    ) -> String? {
        let localCopyUsable = localVerified && localFileExists
        guard !localCopyUsable, !available else { return nil }
        return L10n.conversationAttachmentUnavailable.string
    }

    static func action(
        isDownloading: Bool,
        localVerified: Bool,
        localFileExists: Bool,
        sourceAvailable: Bool
    ) -> AttachmentCardAction? {
        if isDownloading { return .cancelDownload }
        if localVerified && localFileExists { return .openLocalCopy }
        guard sourceAvailable else { return nil }
        return localVerified ? .redownloadMissingLocalCopy : .download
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
