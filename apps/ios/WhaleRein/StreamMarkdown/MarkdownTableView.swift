// Pipe table with GitHub-style full-grid borders (horizontal + vertical
// hairline dividers), continuous edge-to-edge header/zebra backgrounds,
// per-column alignment and table-only horizontal scrolling.

import SwiftUI
import WhaleReinMobile

struct StreamMarkdownTableView: View {
    let alignments: [MarkdownTableAlignment]
    let headers: [[MarkdownInlineSpan]]
    let rows: [[[MarkdownInlineSpan]]]
    let context: StreamMarkdownRenderContext
    let tableOrdinal: Int

    @State private var showAllRows = false
    @ScaledMetric(relativeTo: .subheadline) private var cellFontSize: CGFloat = 15

    private var theme: StreamMarkdownTheme { context.theme }
    private var configuration: StreamMarkdownConfiguration { context.configuration }
    private var copy: StreamMarkdownCopy { configuration.copy }
    private var threshold: Int { max(1, configuration.foldTableRowThreshold) }
    private var columnCount: Int { max(headers.count, rows.map(\.count).max() ?? 0) }
    private var visibleRows: [[[MarkdownInlineSpan]]] {
        showAllRows ? rows : Array(rows.prefix(threshold))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            ViewThatFits(in: .horizontal) {
                tableGrid(expandToFill: true)
                ScrollView(.horizontal, showsIndicators: false) {
                    tableGrid(expandToFill: false)
                        .fixedSize(horizontal: true, vertical: false)
                }
            }
            if rows.count > threshold {
                horizontalDivider
                foldFooter
            }
        }
        .background(theme.tableBackground)
        .clipShape(RoundedRectangle(cornerRadius: theme.tableCornerRadius))
        .overlay(
            RoundedRectangle(cornerRadius: theme.tableCornerRadius)
                .stroke(theme.border, lineWidth: 0.5)
        )
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier(configuration.identifier(.table, tableOrdinal) ?? "")
        .contextMenu {
            Button {
                copyAsMarkdown()
            } label: {
                Label(copy.copyTable, systemImage: "doc.on.doc")
            }
        } preview: {
            ScrollView([.horizontal, .vertical]) {
                tableGrid(expandToFill: false)
                    .fixedSize(horizontal: true, vertical: true)
                    .padding(8)
            }
            .frame(idealWidth: 340, maxWidth: 360, maxHeight: 320)
            .background(theme.tableBackground)
        }
    }

    private func tableGrid(expandToFill: Bool) -> some View {
        Grid(alignment: .leading, horizontalSpacing: 0, verticalSpacing: 0) {
            headerRow
            dividerRow
            ForEach(Array(visibleRows.enumerated()), id: \.offset) { index, row in
                bodyRow(row, isStriped: !index.isMultiple(of: 2))
                if index < visibleRows.count - 1 {
                    dividerRow
                }
            }
        }
        .frame(maxWidth: expandToFill ? .infinity : nil, alignment: .leading)
    }

    private var headerRow: some View {
        GridRow {
            ForEach(0..<columnCount, id: \.self) { column in
                cell(
                    headers.indices.contains(column) ? headers[column] : [],
                    column: column,
                    isHeader: true,
                    background: theme.tableHeaderBackground
                )
            }
        }
    }

    private var dividerRow: some View {
        GridRow {
            horizontalDivider
                .gridCellColumns(max(1, columnCount))
        }
    }

    private var horizontalDivider: some View {
        Rectangle()
            .fill(theme.border.opacity(0.7))
            .frame(height: 0.5)
            .accessibilityHidden(true)
    }

    private func bodyRow(_ row: [[MarkdownInlineSpan]], isStriped: Bool) -> some View {
        let fill = isStriped ? theme.tableHeaderBackground.opacity(0.45) : Color.clear
        return GridRow {
            ForEach(0..<columnCount, id: \.self) { column in
                cell(
                    row.indices.contains(column) ? row[column] : [],
                    column: column,
                    isHeader: false,
                    background: fill
                )
            }
        }
    }

    /// Each cell expands to fill its grid column and row height so backgrounds
    /// form continuous bars and trailing hairline dividers connect seamlessly.
    private func cell(
        _ inlines: [MarkdownInlineSpan],
        column: Int,
        isHeader: Bool,
        background: Color
    ) -> some View {
        let inline = InlineTextBuilder.make(
            inlines,
            theme: theme,
            configuration: configuration,
            baseFontSize: cellFontSize
        )
        let alignment = Alignment(horizontal: horizontalAlignment(column), vertical: .center)
        return Group {
            if let accessible = inline.accessibilityText {
                inline.text
                    .font(isHeader ? theme.captionStrongFont : .subheadline.monospacedDigit())
                    .textRenderer(InlineCodeTextRenderer(background: theme.inlineCodeBackground))
                    .accessibilityLabel(Text(verbatim: accessible))
            } else {
                inline.text
                    .font(isHeader ? theme.captionStrongFont : .subheadline.monospacedDigit())
                    .textRenderer(InlineCodeTextRenderer(background: theme.inlineCodeBackground))
            }
        }
        .foregroundStyle(isHeader ? theme.secondaryLabel : theme.label)
        .fixedSize(horizontal: true, vertical: false)
        .padding(.horizontal, 12)
        .padding(.vertical, isHeader ? 9 : 8)
        .frame(minWidth: 28, maxWidth: .infinity, alignment: alignment)
        .background(background)
        .overlay(alignment: .trailing) {
            if column < columnCount - 1 {
                Rectangle()
                    .fill(theme.border.opacity(0.65))
                    .frame(width: 0.5)
                    .accessibilityHidden(true)
            }
        }
        .gridColumnAlignment(horizontalAlignment(column))
        .accessibilityElement(children: .combine)
    }

    private var foldFooter: some View {
        Button {
            configuration.onInlineLayoutToggle?()
            withAnimation(.easeInOut(duration: 0.15)) { showAllRows.toggle() }
        } label: {
            HStack(spacing: 4) {
                Image(systemName: showAllRows ? "chevron.up" : "chevron.down")
                Text(verbatim: showAllRows ? copy.showFewerRows : copy.showAllRows(rowCount: rows.count))
            }
            .font(theme.captionFont)
            .foregroundStyle(theme.secondaryLabel)
            .frame(maxWidth: .infinity)
            .padding(.vertical, 8)
            .background(theme.tableHeaderBackground.opacity(0.45))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(
            Text(verbatim: showAllRows ? copy.showFewerRows : copy.showAllRows(rowCount: rows.count))
        )
    }

    private func copyAsMarkdown() {
        let formatRow: ([[MarkdownInlineSpan]]) -> String = { cells in
            let rendered = (0..<columnCount).map { column in
                let spans = cells.indices.contains(column) ? cells[column] : []
                return InlineTextBuilder.plainText(spans, configuration: configuration)
                    .replacingOccurrences(of: "|", with: "\\|")
                    .replacingOccurrences(of: "\n", with: " ")
            }
            return "| " + rendered.joined(separator: " | ") + " |"
        }
        let separator = "| " + (0..<columnCount).map { column in
            switch alignments.indices.contains(column) ? alignments[column] : .none {
            case .left: return ":---"
            case .center: return ":---:"
            case .right: return "---:"
            case .none: return "---"
            }
        }.joined(separator: " | ") + " |"
        let markdown = ([formatRow(headers), separator] + rows.map(formatRow)).joined(separator: "\n")
        if let onCopyCode = configuration.onCopyCode {
            onCopyCode(markdown)
        } else {
            StreamMarkdownPasteboard.copy(markdown)
        }
    }

    private func horizontalAlignment(_ column: Int) -> HorizontalAlignment {
        let alignment = alignments.indices.contains(column) ? alignments[column] : .none
        switch alignment {
        case .left, .none: return .leading
        case .center: return .center
        case .right: return .trailing
        }
    }
}
