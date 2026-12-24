// Full-screen reader for one code block.
//
// Split out of `CodeBlockView.swift` to keep that file inside the 300-line view
// budget. The reader shares the block's copy feedback so the header and the
// full-screen toolbar never disagree, which is why the few members it touches
// are module-internal rather than file-private.

import SwiftUI

extension StreamMarkdownCodeBlockView {
    var fullscreenReader: some View {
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
                ToolbarItem(placement: .confirmationAction) {
                    Button {
                        copyContent()
                    } label: {
                        Label(didCopy ? copy.copied : copy.copyCode, systemImage: didCopy ? "checkmark" : "doc.on.doc")
                    }
                }
            }
        }
    }
}
