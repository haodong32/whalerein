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
                .padding(.leading, CGFloat(depth) * theme.listIndent)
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
                .accessibilityLabel(Text(verbatim: checked ? "checked" : "unchecked"))
        } else if ordered {
            Text(verbatim: "\(Int(startIndex) + index).")
                .font(theme.bodyFont.monospacedDigit())
                .foregroundStyle(theme.secondaryLabel)
                .frame(minWidth: 18, alignment: .trailing)
        } else {
            Text(verbatim: bullet)
                .font(theme.bodyFont)
                .foregroundStyle(theme.secondaryLabel)
                .frame(minWidth: 18, alignment: .trailing)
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
        DisclosureGroup(isExpanded: $isExpanded) {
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
            summaryText
        }
        .tint(theme.secondaryLabel)
        .accessibilityElement(children: .contain)
    }

    private var summaryText: Text {
        let inline = InlineTextBuilder.make(
            summary,
            theme: theme,
            configuration: context.configuration,
            baseFontSize: context.bodyFontSize
        )
        return inline.text.font(theme.bodyFont)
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
