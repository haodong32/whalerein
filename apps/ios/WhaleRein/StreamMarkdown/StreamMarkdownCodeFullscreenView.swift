// Full-screen reader for one code block.
//
// Standalone view so the reader owns its navigation chrome and stays decoupled
// from `StreamMarkdownCodeBlockView`'s inline layout state while sharing the
// caller's copy feedback.

import SwiftUI

struct StreamMarkdownCodeFullscreenView: View {
    let languageLabel: String
    let highlightedCode: AttributedString
    let codeFont: Font
    let copy: StreamMarkdownCopy
    let didCopy: Bool
    let onCopy: () -> Void
    let onDismiss: () -> Void

    var body: some View {
        NavigationStack {
            ScrollView([.vertical, .horizontal]) {
                Text(highlightedCode)
                    .font(codeFont)
                    .textSelection(.enabled)
                    .padding()
            }
            .navigationTitle(languageLabel)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(copy.close, action: onDismiss)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(action: onCopy) {
                        Label(
                            didCopy ? copy.copied : copy.copyCode,
                            systemImage: didCopy ? "checkmark" : "doc.on.doc"
                        )
                    }
                }
            }
        }
    }
}
