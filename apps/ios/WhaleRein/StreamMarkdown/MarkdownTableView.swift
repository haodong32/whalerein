// Pipe table with content-adaptive column widths, per-column alignment and
// table-only horizontal scrolling. The old implementation forced a hard
// `minWidth: 420`, which made short tables scroll and dragged wide tables into
// the transcript's horizontal axis; this grid sizes to its content instead.

import SwiftUI
import WhaleReinMobile

struct StreamMarkdownTableView: View {
    let alignments: [MarkdownTableAlignment]
    let headers: [[MarkdownInlineSpan]]
    let rows: [[[MarkdownInlineSpan]]]
    let context: StreamMarkdownRenderContext
    let tableOrdinal: Int

    @State private var showAllRows = false
    @ScaledMetric(relativeTo: .callout) private var cellFontSize: CGFloat = 16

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
            ScrollView(.horizontal, showsIndicators: false) {
                Grid(alignment: .leading, horizontalSpacing: 14, verticalSpacing: 4) {
                    headerRow
                    dividerRow
                    ForEach(Array(visibleRows.enumerated()), id: \.offset) { _, row in
                        bodyRow(row)
                    }
                }
                .padding(theme.codePadding)
                // Content-adaptive widths: the grid is laid out at its natural
                // size and only the enclosing scroll view moves horizontally.
                .fixedSize(horizontal: true, vertical: false)
            }
            if rows.count > threshold { foldFooter }
        }
        .background(theme.tableBackground, in: RoundedRectangle(cornerRadius: theme.tableCornerRadius))
        .overlay(
            RoundedRectangle(cornerRadius: theme.tableCornerRadius)
                .stroke(theme.border, lineWidth: 0.5)
        )
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier(configuration.identifier(.table, tableOrdinal) ?? "")
    }

    private var headerRow: some View {
        GridRow {
            ForEach(0..<columnCount, id: \.self) { column in
                cell(
                    headers.indices.contains(column) ? headers[column] : [],
                    column: column,
                    isHeader: true
                )
            }
        }
        .background(theme.tableHeaderBackground)
    }

    private var dividerRow: some View {
        GridRow {
            Divider()
                .gridCellColumns(columnCount)
                .overlay(theme.border)
        }
    }

    private func bodyRow(_ row: [[MarkdownInlineSpan]]) -> some View {
        GridRow {
            ForEach(0..<columnCount, id: \.self) { column in
                cell(row.indices.contains(column) ? row[column] : [], column: column, isHeader: false)
            }
        }
    }

    private func cell(_ inlines: [MarkdownInlineSpan], column: Int, isHeader: Bool) -> some View {
        let inline = InlineTextBuilder.make(
            inlines,
            theme: theme,
            configuration: configuration,
            baseFontSize: cellFontSize
        )
        return Group {
            if let accessible = inline.accessibilityText {
                inline.text
                    .font(isHeader ? theme.captionStrongFont : theme.calloutFont)
                    .accessibilityLabel(Text(verbatim: accessible))
            } else {
                inline.text
                    .font(isHeader ? theme.captionStrongFont : theme.calloutFont)
            }
        }
        .foregroundStyle(theme.label)
        .fixedSize(horizontal: true, vertical: false)
        .frame(minWidth: 16, alignment: Alignment(horizontal: horizontalAlignment(column), vertical: .top))
        .gridColumnAlignment(horizontalAlignment(column))
        .accessibilityElement(children: .combine)
    }

    private var foldFooter: some View {
        Button {
            withAnimation(.easeInOut(duration: 0.15)) { showAllRows.toggle() }
        } label: {
            HStack(spacing: 4) {
                Image(systemName: showAllRows ? "chevron.up" : "chevron.down")
                Text(verbatim: showAllRows ? copy.collapseCode : copy.showAllRows(rowCount: rows.count))
            }
            .font(theme.captionFont)
            .foregroundStyle(theme.secondaryLabel)
            .frame(maxWidth: .infinity)
            .padding(.vertical, 7)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(
            Text(verbatim: showAllRows ? copy.collapseCode : copy.showAllRows(rowCount: rows.count))
        )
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
