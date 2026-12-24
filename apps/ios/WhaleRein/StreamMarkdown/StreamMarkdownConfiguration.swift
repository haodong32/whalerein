// Host-injected configuration for StreamMarkdown.
//
// The component ships English defaults and never reads the app's localization
// catalog. Hosts override `copy`, the clipboard callbacks, the link handler and
// the accessibility identifier scheme so the same SwiftUI tree renders the
// transcript with WhaleRein's strings and UI-test identifiers.

import SwiftUI
import WhaleReinMobile

/// Kinds of views that carry a host-supplied accessibility identifier.
///
/// The ordinal is the 1-based occurrence of that kind in document order, which
/// preserves the `"<messageId>-<ordinal>"` scheme the UI tests rely on.
enum StreamMarkdownAccessibilityRole: Hashable {
    case codeHeader
    case codeCopy
    case codeCopied
    case table
}

/// Localized copy. Every string is an English default the host may replace.
struct StreamMarkdownCopy {
    var codeBlockTitle = "Code"
    var codePlain = "Plain text"
    var copyCode = "Copy code"
    var copyTable = "Copy table"
    var copied = "Copied"
    var wrapLines = "Wrap lines"
    var scrollLines = "Scroll"
    var expandCodeFormat = "Show all %d lines"
    var collapseCode = "Collapse"
    var showFewerRows = "Show fewer rows"
    var showAllRowsFormat = "Show all %d rows"
    var fullScreen = "View full screen"
    var close = "Close"
    var copyLatex = "Copy LaTeX"
    var details = "Details"
    var footnote = "Footnote"
    var image = "Image"
    var taskChecked = "Checked"
    var taskUnchecked = "Unchecked"
    var alertNote = "Note"
    var alertTip = "Tip"
    var alertImportant = "Important"
    var alertWarning = "Warning"
    var alertCaution = "Caution"

    func expandCode(lineCount: Int) -> String {
        String(format: expandCodeFormat, lineCount)
    }

    func showAllRows(rowCount: Int) -> String {
        String(format: showAllRowsFormat, rowCount)
    }

    func taskLabel(checked: Bool) -> String {
        checked ? taskChecked : taskUnchecked
    }

    /// The accessibility value for a code-block header: the language when one
    /// is present, otherwise the localized plain-text description. Without
    /// this a language-less block announced its title twice.
    func codeHeaderValue(for language: String?) -> String {
        guard let language, !language.isEmpty else { return codePlain }
        return language
    }

    func alertTitle(for kind: MarkdownAlertKind) -> String {
        switch kind {
        case .note: return alertNote
        case .tip: return alertTip
        case .important: return alertImportant
        case .warning: return alertWarning
        case .caution: return alertCaution
        }
    }
}

/// Everything the renderer needs that is not part of the document itself.
struct StreamMarkdownConfiguration {
    /// Code blocks longer than this many lines start folded (25 by default).
    var foldCodeLineThreshold = 25
    /// Tables longer than this many rows start folded (30 by default).
    var foldTableRowThreshold = 30
    /// Whether the code reader shows a line-number gutter.
    var showLineNumbers = true
    /// Whether code blocks start in soft-wrap mode instead of horizontal
    /// scrolling. Each block still owns its own local toggle; this value only
    /// seeds that state, so a per-block toggle never changes the default.
    var defaultWrapCodeLines = false
    /// Formula renderer; `nil` renders formulas as monospaced source text.
    var mathRenderer: MathRenderer?
    /// Optional host view that takes over a code block (for example Mermaid).
    var customCodeBlockView: ((String?, String) -> AnyView?)?
    /// Optional on-device highlighter used when the IR carries no spans.
    var fallbackHighlighter: ((String, String?) -> [MarkdownHighlightSpan])?
    /// Called for links whose IR `allowed` flag is true; `nil` uses the
    /// environment's default `openURL` handling.
    var onOpenLink: ((URL) -> Void)?
    /// Clipboard sink for the code-block copy button.
    var onCopyCode: ((String) -> Void)?
    /// Clipboard sink for the formula long-press copy action.
    var onCopyLatex: ((String) -> Void)?
    /// Called when the reader toggles an inline disclosure or layout mode
    /// (code fold/wrap, table expand, `<details>`) so a hosting transcript
    /// can release bottom-pinning before self-sizing runs.
    var onInlineLayoutToggle: (() -> Void)?
    /// Accessibility identifiers for code/table controls, keyed by role and
    /// 1-based document-order ordinal.
    var accessibilityIdentifier: ((StreamMarkdownAccessibilityRole, Int) -> String?)?
    /// Localized copy; hosts replace the fields they translate.
    var copy = StreamMarkdownCopy()
    /// Parse options for the Rust engine. The component only overrides
    /// `streaming` per render.
    var parseOptions: MarkdownParseOptions = defaultMarkdownParseOptions()
    /// Hard cap on nested arena resolution, independent of the Rust limit.
    var renderDepthLimit = 32

    /// Parse options for one render, with the streaming flag applied.
    func options(streaming: Bool) -> MarkdownParseOptions {
        var options = parseOptions
        options.streaming = streaming
        return options
    }

    func identifier(_ role: StreamMarkdownAccessibilityRole, _ ordinal: Int) -> String? {
        accessibilityIdentifier?(role, ordinal)
    }
}
