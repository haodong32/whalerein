// Block-level formula: centred, horizontally scrollable, long-press copy,
// streaming/invalid fallback to monospaced source, VoiceOver reads raw LaTeX.

import SwiftUI
import WhaleReinMobile

struct StreamMarkdownMathBlockView: View {
    let latex: String
    let isClosed: Bool
    let context: StreamMarkdownRenderContext

    @ScaledMetric(relativeTo: .title3) private var mathFontSize: CGFloat = 22

    private var theme: StreamMarkdownTheme { context.theme }
    private var configuration: StreamMarkdownConfiguration { context.configuration }

    var body: some View {
        Group {
            if isClosed, !latex.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
               let rendered = configuration.mathRenderer?.image(
                   for: latex,
                   fontSize: mathFontSize,
                   colorScheme: context.colorScheme
               ) {
                ViewThatFits(in: .horizontal) {
                    rendered
                        .padding(.vertical, 6)
                        .frame(maxWidth: .infinity, alignment: .center)
                    ScrollView(.horizontal, showsIndicators: false) {
                        rendered
                            .padding(.vertical, 6)
                            .padding(.horizontal, 2)
                    }
                }
                .accessibilityElement(children: .ignore)
                .accessibilityLabel(
                    Text(verbatim: configuration.mathRenderer?.accessibilityLabel(for: latex) ?? latex)
                )
            } else {
                // Streaming (unclosed `$$`/`\[`) and invalid LaTeX degrade to
                // the monospaced source instead of a blank or crashing view.
                Text(verbatim: latex.isEmpty ? "$$" : latex)
                    .font(theme.inlineMathFallbackFont)
                    .foregroundStyle(theme.secondaryLabel)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.vertical, 6)
            }
        }
        .frame(maxWidth: .infinity, alignment: .center)
        .contextMenu {
            Button {
                copyLatex()
            } label: {
                Label(configuration.copy.copyLatex, systemImage: "doc.on.doc")
            }
        }
    }

    private func copyLatex() {
        if let onCopyLatex = configuration.onCopyLatex {
            onCopyLatex(latex)
        } else {
            StreamMarkdownPasteboard.copy(latex)
        }
    }
}
