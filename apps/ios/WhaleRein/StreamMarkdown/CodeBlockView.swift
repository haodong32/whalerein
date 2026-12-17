// Fenced code block: header chrome, line numbers, wrap/scroll modes, diff
// tints, folding, full-screen reader and copy.
//
// Alignment rule: the scroll mode keeps a fixed gutter next to one horizontally
// scrolling text, while the soft-wrap and diff modes render one `HStack` per
// line so a wrapped long line can never push its neighbours' line numbers out
// of alignment.

import SwiftUI
import WhaleReinMobile

struct StreamMarkdownCodeBlockView: View {
    let language: String?
    let content: String
    let spans: [MarkdownHighlightSpan]
    let isClosed: Bool
    let context: StreamMarkdownRenderContext
    let codeOrdinal: Int

    @State private var isWrapped = false
    @State private var isExpanded = false
    @State private var isFullscreen = false
    @State private var didCopy = false

    private var theme: StreamMarkdownTheme { context.theme }
    private var configuration: StreamMarkdownConfiguration { context.configuration }
    private var copy: StreamMarkdownCopy { configuration.copy }
    private var threshold: Int { max(1, configuration.foldCodeLineThreshold) }

    private var languageLabel: String {
        guard let language, !language.isEmpty else { return copy.codeBlockTitle }
        return language
    }

    private var isDiff: Bool {
        guard let language else { return false }
        return ["diff", "patch", "udiff"].contains(language.lowercased())
    }

    /// Spans from the Rust IR, or a host fallback highlighter when the language
    /// has no registered grammar.
    private var resolvedSpans: [MarkdownHighlightSpan] {
        if !spans.isEmpty { return spans }
        return configuration.fallbackHighlighter?(content, language) ?? []
    }

    private var isFolded: Bool { lines.count > threshold && !isExpanded }
    private var lines: [StreamMarkdownCodeLine] { layout.lines }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            header
            Divider().overlay(theme.border)
            if let custom = configuration.customCodeBlockView?(language, content) {
                custom.padding(theme.codePadding)
            } else if isDiff || isWrapped || isFolded {
                wrappedBody
            } else {
                scrollBody
            }
            if lines.count > threshold { foldFooter }
            if didCopy {
                Label(copy.copied, systemImage: "checkmark.circle.fill")
                    .font(theme.captionFont)
                    .foregroundStyle(theme.secondaryLabel)
                    .padding(.horizontal, theme.codePadding)
                    .padding(.bottom, 8)
                    .accessibilityIdentifier(configuration.identifier(.codeCopied, codeOrdinal) ?? "")
                    .accessibilityLabel(Text(verbatim: copy.copied))
            }
        }
        .background(theme.blockBackground, in: RoundedRectangle(cornerRadius: theme.codeCornerRadius))
        .overlay(
            RoundedRectangle(cornerRadius: theme.codeCornerRadius)
                .stroke(theme.border, lineWidth: 0.5)
        )
        .accessibilityElement(children: .contain)
        .sheet(isPresented: $isFullscreen) { fullscreenReader }
    }

    // MARK: - Header

    private var header: some View {
        HStack(spacing: 10) {
            Text(verbatim: languageLabel)
                .font(theme.captionStrongFont)
                .foregroundStyle(theme.secondaryLabel)
                .accessibilityLabel(Text(verbatim: copy.codeBlockTitle))
                .accessibilityValue(Text(verbatim: languageLabel))
                .accessibilityIdentifier(configuration.identifier(.codeHeader, codeOrdinal) ?? "")
            Spacer(minLength: 0)
            if !isDiff {
                controlButton(
                    systemImage: isWrapped ? "arrow.left.and.right" : "text.alignleft",
                    label: isWrapped ? copy.scrollLines : copy.wrapLines
                ) {
                    isWrapped.toggle()
                }
            }
            controlButton(systemImage: "arrow.up.left.and.arrow.down.right", label: copy.fullScreen) {
                isFullscreen = true
            }
            controlButton(
                systemImage: didCopy ? "checkmark" : "doc.on.doc",
                label: copy.copyCode,
                identifier: configuration.identifier(.codeCopy, codeOrdinal)
            ) {
                copyContent()
            }
        }
        .padding(.horizontal, theme.codePadding)
        .padding(.vertical, 8)
    }

    private func controlButton(
        systemImage: String,
        label: String,
        identifier: String? = nil,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            Image(systemName: systemImage)
                .font(theme.captionFont)
                .foregroundStyle(theme.secondaryLabel)
                .frame(width: 22, height: 22)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(verbatim: label))
        .accessibilityIdentifier(identifier ?? "")
    }

    // MARK: - Bodies

    /// Scroll mode: fixed equal-width gutter beside one horizontally scrolling
    /// text. Line heights match because both sides use `theme.codeFont`.
    private var scrollBody: some View {
        HStack(alignment: .top, spacing: 8) {
            if configuration.showLineNumbers {
                lineNumberGutter(count: visibleText.lineCount)
                    .padding(.top, 8)
            }
            ScrollView(.horizontal, showsIndicators: false) {
                Text(theme.highlightedCode(visibleText.content, spans: visibleText.spans))
                    .textSelection(.enabled)
                    .fixedSize(horizontal: true, vertical: false)
                    .padding(.top, 8)
                    .padding(.bottom, 10)
            }
        }
        .padding(.leading, theme.codePadding)
        .padding(.trailing, theme.codePadding)
    }

    /// Soft-wrap and diff modes: one row per line keeps numbers glued to their
    /// line, including when a line wraps.
    private var wrappedBody: some View {
        VStack(alignment: .leading, spacing: 0) {
            ForEach(visibleLines) { line in
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    if configuration.showLineNumbers {
                        Text(verbatim: "\(line.number)")
                            .font(theme.codeFont.monospacedDigit())
                            .foregroundStyle(theme.secondaryLabel)
                            .frame(minWidth: gutterWidth, alignment: .trailing)
                    }
                    Text(theme.highlightedCode(line.text, spans: line.spans))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .fixedSize(horizontal: false, vertical: true)
                        .padding(.vertical, 1)
                }
                .padding(.horizontal, 2)
                .background(line.tint ?? Color.clear)
                .accessibilityElement(children: .combine)
            }
        }
        .padding(.horizontal, theme.codePadding)
        .padding(.vertical, 6)
    }

    private func lineNumberGutter(count: Int) -> some View {
        VStack(alignment: .trailing, spacing: 0) {
            ForEach(0..<count, id: \.self) { offset in
                Text(verbatim: "\(offset + 1)")
                    .font(theme.codeFont.monospacedDigit())
                    .foregroundStyle(theme.secondaryLabel)
                    .frame(minWidth: gutterWidth, alignment: .trailing)
            }
        }
        .accessibilityHidden(true)
    }

    private var foldFooter: some View {
        Button {
            withAnimation(.easeInOut(duration: 0.15)) { isExpanded.toggle() }
        } label: {
            HStack(spacing: 4) {
                Image(systemName: isExpanded ? "chevron.up" : "chevron.down")
                Text(verbatim: isExpanded ? copy.collapseCode : copy.expandCode(lineCount: lines.count))
            }
            .font(theme.captionFont)
            .foregroundStyle(theme.secondaryLabel)
            .frame(maxWidth: .infinity)
            .padding(.vertical, 7)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(verbatim: isExpanded ? copy.collapseCode : copy.expandCode(lineCount: lines.count)))
    }

    // MARK: - Full screen

    private var fullscreenReader: some View {
        NavigationStack {
            ScrollView([.vertical, .horizontal]) {
                Text(theme.highlightedCode(content, spans: resolvedSpans))
                    .font(theme.codeFont)
                    .textSelection(.enabled)
                    .padding()
            }
            .navigationTitle(languageLabel)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(copy.close) { isFullscreen = false }
                }
            }
        }
    }

    // MARK: - Visible content

    private var visibleText: (content: String, spans: [MarkdownHighlightSpan], lineCount: Int) {
        guard isFolded else { return (content, resolvedSpans, max(1, lines.count)) }
        let visible = Array(lines.prefix(threshold))
        let truncated = visible.map(\.text).joined(separator: "\n")
        let limit = UInt32(truncated.utf8.count)
        let clamped = resolvedSpans.compactMap { span -> MarkdownHighlightSpan? in
            guard span.start < limit else { return nil }
            let end = min(span.end, limit)
            guard end > span.start else { return nil }
            return MarkdownHighlightSpan(start: span.start, end: end, kind: span.kind)
        }
        return (truncated, clamped, visible.count)
    }

    private var visibleLines: [StreamMarkdownCodeLine] {
        isFolded ? Array(lines.prefix(threshold)) : lines
    }

    private var layout: StreamMarkdownCodeLineLayout {
        StreamMarkdownCodeLineLayout.make(
            content: content,
            spans: resolvedSpans,
            isDiff: isDiff,
            addTint: theme.diffAddTint,
            deleteTint: theme.diffDeleteTint,
            hunkTint: theme.diffHunkTint
        )
    }

    private var gutterWidth: CGFloat { layout.gutterWidth }

    private func copyContent() {
        if let onCopyCode = configuration.onCopyCode {
            onCopyCode(content)
        } else {
            StreamMarkdownPasteboard.copy(content)
        }
        didCopy = true
    }
}
