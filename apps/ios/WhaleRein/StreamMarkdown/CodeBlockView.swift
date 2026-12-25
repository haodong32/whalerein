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

    @State private var wrap: StreamMarkdownCodeWrap
    @State private var isExpanded = false
    @State private var isFullscreen = false
    @State private var didCopy = false
    @State private var copyResetTask: Task<Void, Never>?

    /// Seeds per-block wrap mode from host configuration; subsequent changes sync via `onChange`.
    init(
        language: String?, content: String, spans: [MarkdownHighlightSpan],
        isClosed: Bool, context: StreamMarkdownRenderContext, codeOrdinal: Int
    ) {
        self.language = language
        self.content = content
        self.spans = spans
        self.isClosed = isClosed
        self.context = context
        self.codeOrdinal = codeOrdinal
        _wrap = State(initialValue: StreamMarkdownCodeWrap(configuration: context.configuration))
    }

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
    /// has no registered lexer.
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
            } else if isDiff || wrap.isWrapped {
                wrappedBody
            } else {
                scrollBody
            }
            if lines.count > threshold { foldFooter }
        }
        .background(theme.blockBackground, in: RoundedRectangle(cornerRadius: theme.codeCornerRadius))
        .overlay(
            RoundedRectangle(cornerRadius: theme.codeCornerRadius)
                .stroke(theme.border, lineWidth: 0.5)
        )
        .accessibilityElement(children: .contain)
        .onChange(of: configuration.defaultWrapCodeLines) { _, newDefault in
            wrap.syncDefault(newDefault)
        }
        .sheet(isPresented: $isFullscreen) {
            StreamMarkdownCodeFullscreenView(
                languageLabel: languageLabel,
                highlightedCode: theme.highlightedCode(content, spans: resolvedSpans),
                codeFont: theme.codeFont,
                copy: copy,
                didCopy: didCopy,
                onCopy: copyContent,
                onDismiss: { isFullscreen = false }
            )
        }
        .onDisappear { copyResetTask?.cancel() }
    }

    // MARK: - Header

    private var header: some View {
        HStack(spacing: 10) {
            Text(verbatim: languageLabel)
                .font(theme.captionStrongFont)
                .foregroundStyle(theme.secondaryLabel)
                .accessibilityLabel(Text(verbatim: copy.codeBlockTitle))
                .accessibilityValue(Text(verbatim: copy.codeHeaderValue(for: language)))
                .accessibilityIdentifier(configuration.identifier(.codeHeader, codeOrdinal) ?? "")
            Spacer(minLength: 0)
            if !isDiff {
                controlButton(
                    systemImage: wrap.isWrapped ? "arrow.left.and.right" : "text.alignleft",
                    label: wrap.isWrapped ? copy.scrollLines : copy.wrapLines
                ) {
                    configuration.onInlineLayoutToggle?()
                    wrap.toggle()
                }
            }
            controlButton(systemImage: "arrow.up.left.and.arrow.down.right", label: copy.fullScreen) {
                isFullscreen = true
            }
            if didCopy {
                Button(action: copyContent) {
                    HStack(spacing: 3) {
                        Image(systemName: "checkmark")
                        Text(verbatim: copy.copied)
                    }
                    .font(theme.captionFont)
                    .foregroundStyle(theme.secondaryLabel)
                    .frame(height: 22)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(Text(verbatim: copy.copied))
                .accessibilityIdentifier(configuration.identifier(.codeCopied, codeOrdinal) ?? "")
            } else {
                controlButton(
                    systemImage: "doc.on.doc",
                    label: copy.copyCode,
                    identifier: configuration.identifier(.codeCopy, codeOrdinal)
                ) {
                    copyContent()
                }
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
    /// text. Both sides render one multi-line `Text` with `theme.codeFont` so
    /// CoreText line heights stay locked across arbitrary line counts.
    private var scrollBody: some View {
        let slice = scrollText
        return HStack(alignment: .top, spacing: 8) {
            if configuration.showLineNumbers {
                lineNumberGutter(count: slice.lineCount)
                    .padding(.vertical, 8)
            }
            ScrollView(.horizontal, showsIndicators: false) {
                Text(theme.highlightedCode(slice.content, spans: slice.spans))
                    .textSelection(.enabled)
                    .fixedSize(horizontal: true, vertical: false)
                    .padding(.vertical, 8)
                    .padding(.trailing, theme.codePadding)
            }
        }
        .padding(.leading, theme.codePadding)
    }

    /// Soft-wrap and diff modes: one row per line keeps numbers glued to their
    /// line, including when a line wraps. Horizontal padding sits inside the
    /// row background so diff tints extend edge-to-edge across the card.
    private var wrappedBody: some View {
        VStack(alignment: .leading, spacing: 0) {
            ForEach(visibleLines) { line in
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    if configuration.showLineNumbers {
                        Text(verbatim: "\(line.number)")
                            .font(theme.codeFont)
                            .foregroundStyle(theme.secondaryLabel)
                            .frame(minWidth: gutterWidth, alignment: .trailing)
                    }
                    Text(theme.highlightedCode(line.text, spans: line.spans))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .fixedSize(horizontal: false, vertical: true)
                        .padding(.vertical, 1)
                }
                .padding(.horizontal, theme.codePadding)
                .background(line.tint ?? Color.clear)
                .accessibilityElement(children: .combine)
            }
        }
        .padding(.vertical, 6)
    }

    private func lineNumberGutter(count: Int) -> some View {
        let numbers = (1...max(1, count)).map(String.init).joined(separator: "\n")
        return Text(verbatim: numbers)
            .font(theme.codeFont)
            .foregroundStyle(theme.secondaryLabel)
            .multilineTextAlignment(.trailing)
            .frame(minWidth: gutterWidth, alignment: .trailing)
            .accessibilityHidden(true)
    }

    private var foldFooter: some View {
        Button {
            configuration.onInlineLayoutToggle?()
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

    // MARK: - Visible content

    private var scrollText: (content: String, spans: [MarkdownHighlightSpan], lineCount: Int) {
        let raw = content.hasSuffix("\n") ? String(content.dropLast()) : content
        let sliced: String
        let count: Int
        if isFolded {
            sliced = raw.split(separator: "\n", omittingEmptySubsequences: false)
                .prefix(threshold)
                .joined(separator: "\n")
            count = max(1, min(threshold, lines.count))
        } else {
            sliced = raw
            count = max(1, lines.count)
        }
        let limit = UInt32(sliced.utf8.count)
        let clamped = resolvedSpans.compactMap { span -> MarkdownHighlightSpan? in
            guard span.start < limit else { return nil }
            let end = min(span.end, limit)
            guard end > span.start else { return nil }
            return MarkdownHighlightSpan(start: span.start, end: end, kind: span.kind)
        }
        return (sliced, clamped, count)
    }

    private var visibleLines: [StreamMarkdownCodeLine] {
        isFolded ? Array(lines.prefix(threshold)) : lines
    }

    private var layout: StreamMarkdownCodeLineLayout {
        StreamMarkdownCodeLineLayout.cached(
            content: content, spans: resolvedSpans, isDiff: isDiff,
            addTint: theme.diffAddTint, deleteTint: theme.diffDeleteTint, hunkTint: theme.diffHunkTint
        )
    }

    private var gutterWidth: CGFloat { layout.gutterWidth }

    func copyContent() {
        if let onCopyCode = configuration.onCopyCode { onCopyCode(content) } else { StreamMarkdownPasteboard.copy(content) }
        didCopy = true
        copyResetTask?.cancel()
        copyResetTask = Task { @MainActor in
            try? await Task.sleep(nanoseconds: 1_800_000_000)
            guard !Task.isCancelled else { return }
            didCopy = false
        }
    }
}
