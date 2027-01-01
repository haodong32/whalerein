// WhaleRein adapter for the business-neutral StreamMarkdown component.
//
// Everything the component needs from the app is injected here: localized copy
// from `L10n`, clipboard writes through `PlatformPasteboard`, the SwiftMath
// formula renderer and the accessibility identifiers the UI tests assert on.
// The `"<messageId>-<ordinal>"` scheme is preserved: the component numbers code
// blocks and tables in document order, so adding a heading or list never
// renumbers a copy identifier.

import SwiftUI
#if canImport(UIKit)
import UIKit
#endif

/// `UserDefaults` keys for Markdown reader preferences. The raw values are part
/// of the settings contract (snapshot tests and @AppStorage agree on them), so
/// the literal lives here once instead of in every reader.
enum MarkdownPreferences {
    static let wrapCodeLinesKey = "whalerein.markdown.wrapCodeLines"
}

struct MarkdownView: View {
    let text: String
    let messageId: String
    var isStreaming = false
    /// Explicit value threaded from the app root. Never read from
    /// `UserDefaults` here so transcript cells stay cheap and snapshot renders
    /// stay hermetic.
    var defaultWrapCodeLines = false
    var onInlineLayoutToggle: (() -> Void)? = nil
    /// Called after a workspace reference was copied, so the owning row can show
    /// its confirmation. Opening and copying need no owner and always work.
    var onPathCopied: ((String) -> Void)? = nil

    var body: some View {
        StreamMarkdownView(
            text: text,
            isStreaming: isStreaming,
            theme: .system,
            configuration: configuration
        )
    }

    var configuration: StreamMarkdownConfiguration {
        var configuration = StreamMarkdownConfiguration()
        configuration.mathRenderer = SwiftMathRenderer.shared
        configuration.copy = .whaleRein
        configuration.defaultWrapCodeLines = defaultWrapCodeLines
        configuration.onCopyCode = { PlatformPasteboard.setString($0) }
        configuration.onCopyLatex = { PlatformPasteboard.setString($0) }
        configuration.onInlineLayoutToggle = onInlineLayoutToggle
        configuration.onOpenLink = { url in
            // The component hands every tappable link here. Without a handler it
            // falls back to the environment's system action, which silently
            // refuses a scheme-less URL: a workspace reference rendered as a
            // link would then look tappable and do nothing.
            switch MarkdownLinkPolicy.action(for: url) {
            case .open(let target):
                #if canImport(UIKit)
                UIApplication.shared.open(target)
                #endif
            case .copyPath(let path):
                PlatformPasteboard.setString(path)
                onPathCopied?(path)
            case .ignore:
                break
            }
        }
        configuration.accessibilityIdentifier = { role, ordinal in
            switch role {
            case .codeHeader: return "code.header.\(messageId)-\(ordinal)"
            case .codeCopy: return "code.copy.\(messageId)-\(ordinal)"
            case .codeCopied: return "code.copied"
            case .table: return "markdown.table.\(messageId)-\(ordinal)"
            }
        }
        return configuration
    }
}

private extension StreamMarkdownCopy {
    /// Component copy translated through the app's string catalog for every
    /// user-visible label the renderer emits.
    static var whaleRein: StreamMarkdownCopy {
        var copy = StreamMarkdownCopy()
        copy.codeBlockTitle = L10n.conversationCodeBlock.string
        copy.codePlain = L10n.conversationCodePlain.string
        copy.copyCode = L10n.conversationCopyCode.string
        copy.copyTable = L10n.conversationCopyTable.string
        copy.copied = L10n.commonCopied.string
        copy.collapseCode = L10n.conversationCollapseCode.string
        copy.showFewerRows = L10n.conversationShowFewerRows.string
        copy.wrapLines = L10n.conversationWrapLines.string
        copy.scrollLines = L10n.conversationScrollLines.string
        copy.expandCodeFormat = L10n.conversationExpandCodeFormat.string
        copy.showAllRowsFormat = L10n.conversationShowAllRowsFormat.string
        copy.fullScreen = L10n.conversationFullScreen.string
        copy.copyLatex = L10n.conversationCopyLatex.string
        copy.footnote = L10n.conversationFootnote.string
        copy.image = L10n.conversationImage.string
        copy.alertNote = L10n.conversationAlertNote.string
        copy.alertTip = L10n.conversationAlertTip.string
        copy.alertImportant = L10n.conversationAlertImportant.string
        copy.alertWarning = L10n.conversationAlertWarning.string
        copy.alertCaution = L10n.conversationAlertCaution.string
        copy.taskChecked = L10n.conversationTaskChecked.string
        copy.taskUnchecked = L10n.conversationTaskUnchecked.string
        copy.close = L10n.commonClose.string
        return copy
    }
}
