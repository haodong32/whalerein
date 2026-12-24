// Nested containers: lists (ordered markers, task checkboxes, per-depth
// bullets), quotes with GitHub alert chrome, interactive `<details>` and
// footnote definitions.

import SwiftUI
import WhaleReinMobile

/// A list block. Items render their own child blocks through the arena, so an
/// item can hold a paragraph, another list, a code block or a quote.
struct StreamMarkdownListBlockView: View {
    let ordered: Bool
    let startIndex: UInt32
    let items: [MarkdownListItem]
    let context: StreamMarkdownRenderContext
    let depth: Int
    let visited: Set<UInt32>
    let childDepth: Int

    private var theme: StreamMarkdownTheme { context.theme }
    private var copy: StreamMarkdownCopy { context.configuration.copy }

    var body: some View {
        VStack(alignment: .leading, spacing: theme.listItemSpacing) {
            ForEach(Array(items.enumerated()), id: \.offset) { index, item in
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    marker(index: index, item: item)
                    VStack(alignment: .leading, spacing: 4) {
                        StreamMarkdownBlockListView(
                            context: context,
                            ids: item.childBlockIds,
                            depth: childDepth,
                            visited: visited
                        )
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                .accessibilityElement(children: .contain)
            }
        }
    }

    @ViewBuilder
    private func marker(index: Int, item: MarkdownListItem) -> some View {
        if let checked = item.checked {
            Image(systemName: checked ? "checkmark.square.fill" : "square")
                .font(theme.bodyFont)
                .foregroundStyle(checked ? theme.linkColor : theme.secondaryLabel)
                .frame(minWidth: 18, alignment: .leading)
                .accessibilityLabel(Text(verbatim: copy.taskLabel(checked: checked)))
        } else if ordered {
            Text(verbatim: "\(Int(startIndex) + index).")
                .font(theme.bodyFont.monospacedDigit())
                .foregroundStyle(theme.secondaryLabel)
                .frame(minWidth: 18, alignment: .trailing)
                .accessibilityHidden(true)
        } else {
            Text(verbatim: bullet)
                .font(theme.bodyFont)
                .foregroundStyle(theme.secondaryLabel)
                .frame(minWidth: 18, alignment: .trailing)
                .accessibilityHidden(true)
        }
    }

    private var bullet: String {
        switch depth {
        case 0: return "\u{2022}"
        case 1: return "\u{25E6}"
        default: return "\u{25AA}"
        }
    }
}

/// A block quote, with GitHub alert colour/icon when the IR flags an alert.
struct StreamMarkdownQuoteBlockView: View {
    let alert: MarkdownAlertKind?
    let childBlockIds: [UInt32]
    let context: StreamMarkdownRenderContext
    let depth: Int
    let visited: Set<UInt32>

    private var theme: StreamMarkdownTheme { context.theme }
    private var copy: StreamMarkdownCopy { context.configuration.copy }
    private var tint: Color { alert.map(color(for:)) ?? theme.quoteDefaultBar }

    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            RoundedRectangle(cornerRadius: 1.5)
                .fill(tint)
                .frame(width: theme.quoteBarWidth)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 6) {
                if let alert {
                    Label {
                        Text(verbatim: copy.alertTitle(for: alert))
                    } icon: {
                        Image(systemName: icon(for: alert))
                    }
                    .font(theme.captionStrongFont)
                    .foregroundStyle(tint)
                    .accessibilityLabel(Text(verbatim: copy.alertTitle(for: alert)))
                }
                StreamMarkdownBlockListView(
                    context: context,
                    ids: childBlockIds,
                    depth: depth,
                    visited: visited
                )
                .foregroundStyle(alert == nil ? theme.quoteDefaultText : theme.label)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .fixedSize(horizontal: false, vertical: true)
        .accessibilityElement(children: .contain)
    }

    private func color(for alert: MarkdownAlertKind) -> Color {
        switch alert {
        case .note: return theme.alertNote
        case .tip: return theme.alertTip
        case .important: return theme.alertImportant
        case .warning: return theme.alertWarning
        case .caution: return theme.alertCaution
        }
    }

    private func icon(for alert: MarkdownAlertKind) -> String {
        switch alert {
        case .note: return "info.circle"
        case .tip: return "lightbulb"
        case .important: return "exclamationmark.circle"
        case .warning: return "exclamationmark.triangle"
        case .caution: return "exclamationmark.octagon"
        }
    }
}

/// An interactive `<details>` disclosure. The IR does not carry the HTML `open`
/// attribute, so the block starts collapsed like GitHub and can be expanded by
/// tapping the summary.
struct StreamMarkdownDetailsBlockView: View {
    let summary: [MarkdownInlineSpan]
    let childBlockIds: [UInt32]
    let context: StreamMarkdownRenderContext
    let depth: Int
    let visited: Set<UInt32>

    @State private var isExpanded = false

    private var theme: StreamMarkdownTheme { context.theme }

    var body: some View {
        DisclosureGroup(isExpanded: Binding(
            get: { isExpanded },
            set: { next in
                if next != isExpanded { context.configuration.onInlineLayoutToggle?() }
                isExpanded = next
            }
        )) {
            VStack(alignment: .leading, spacing: 4) {
                StreamMarkdownBlockListView(
                    context: context,
                    ids: childBlockIds,
                    depth: depth,
                    visited: visited
                )
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.top, 4)
        } label: {
            summaryLabel
        }
        .tint(theme.secondaryLabel)
        .accessibilityElement(children: .contain)
    }

    private var summaryLabel: some View {
        let content = StreamMarkdownDetailsSummaryContent(
            summary,
            theme: theme,
            configuration: context.configuration,
            baseFontSize: context.bodyFontSize
        )
        let hasInlineCode = summary.contains { span in
            if case .code = span.kind { return true }
            return false
        }
        return Group {
            if let accessible = content.accessibilityText {
                summaryText(content.text, hasInlineCode: hasInlineCode)
                    .accessibilityLabel(Text(verbatim: accessible))
            } else {
                summaryText(content.text, hasInlineCode: hasInlineCode)
            }
        }
    }

    /// Only styled summaries take the custom renderer; plain labels keep the
    /// default text rasterisation that existing goldens were recorded with.
    @ViewBuilder
    private func summaryText(_ text: Text, hasInlineCode: Bool) -> some View {
        if hasInlineCode {
            text.textRenderer(InlineCodeTextRenderer(background: theme.inlineCodeBackground))
        } else {
            text
        }
    }
}

/// Summary content for a `<details>` disclosure. Formulas are image-backed, so
/// the summary must carry the same raw-LaTeX accessibility label as a normal
/// paragraph instead of relying on the visible text.
struct StreamMarkdownDetailsSummaryContent {
    let text: Text
    let accessibilityText: String?

    init(
        _ summary: [MarkdownInlineSpan],
        theme: StreamMarkdownTheme,
        configuration: StreamMarkdownConfiguration,
        baseFontSize: CGFloat
    ) {
        let inline = InlineTextBuilder.make(
            summary,
            theme: theme,
            configuration: configuration,
            baseFontSize: baseFontSize
        )
        self.text = inline.text.font(theme.bodyFont)
        self.accessibilityText = inline.accessibilityText
    }
}

/// A footnote definition: rendered where the Markdown author placed it.
struct StreamMarkdownFootnoteBlockView: View {
    let label: String
    let childBlockIds: [UInt32]
    let context: StreamMarkdownRenderContext
    let depth: Int
    let visited: Set<UInt32>

    private var theme: StreamMarkdownTheme { context.theme }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(verbatim: "[\(label)]")
                .font(theme.captionStrongFont)
                .foregroundStyle(theme.secondaryLabel)
                .accessibilityLabel(Text(verbatim: "\(context.configuration.copy.footnote) \(label)"))
            StreamMarkdownBlockListView(
                context: context,
                ids: childBlockIds,
                depth: depth,
                visited: visited
            )
            .font(theme.captionFont)
        }
        .padding(.leading, 8)
        .accessibilityElement(children: .contain)
    }
}
