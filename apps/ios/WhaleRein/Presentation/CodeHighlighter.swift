// Thin compatibility shim for the source-file preview, which renders a local
// file rather than a message body. Message rendering goes through
// `StreamMarkdownView`; the highlighting itself is the Rust engine's, so this
// helper only styles the returned semantic spans.

import Foundation
import SwiftUI

enum CodeHighlighter {
    static func highlight(_ code: String, language: String?) -> AttributedString {
        let spans = StreamMarkdownEngine.highlight(code, language: language)
        return StreamMarkdownTheme.system.highlightedCode(code, spans: spans)
    }
}
