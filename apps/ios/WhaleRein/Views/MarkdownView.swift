// WhaleRein adapter for the business-neutral StreamMarkdown component.
//
// Everything the component needs from the app is injected here: localized copy
// from `L10n`, clipboard writes through `PlatformPasteboard`, the SwiftMath
// formula renderer and the accessibility identifiers the UI tests assert on.
// The `"<messageId>-<ordinal>"` scheme is preserved: the component numbers code
// blocks and tables in document order, so adding a heading or list never
// renumbers a copy identifier.

import SwiftUI

struct MarkdownView: View {
    let text: String
    let messageId: String
    var isStreaming = false

    var body: some View {
        StreamMarkdownView(
            text: text,
            isStreaming: isStreaming,
            theme: .system,
            configuration: configuration
        )
    }

    private var configuration: StreamMarkdownConfiguration {
        var configuration = StreamMarkdownConfiguration()
        configuration.mathRenderer = SwiftMathRenderer()
        configuration.copy = .whaleRein
        configuration.onCopyCode = { PlatformPasteboard.setString($0) }
        configuration.onCopyLatex = { PlatformPasteboard.setString($0) }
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
    /// Component copy translated through the app's string catalog. Strings
    /// without a catalog entry keep the component's English default.
    static var whaleRein: StreamMarkdownCopy {
        var copy = StreamMarkdownCopy()
        copy.codeBlockTitle = L10n.conversationCodeBlock.string
        copy.codePlain = L10n.conversationCodePlain.string
        copy.copyCode = L10n.conversationCopyCode.string
        copy.copied = L10n.commonCopied.string
        copy.expandCodeFormat = L10n.conversationShowDetails.string
        copy.collapseCode = L10n.conversationHideDetails.string
        copy.close = L10n.commonClose.string
        return copy
    }
}
