// Tests for the Markdown link target policy: which targets the transcript can
// open, which it copies as a workspace reference, and which stay inert.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Markdown link policy")
struct MarkdownLinkPolicyTests {
    private func action(_ raw: String) -> MarkdownLinkAction {
        guard let url = URL(string: raw) else {
            Issue.record("URL(string:) rejected \(raw)")
            return .ignore
        }
        return MarkdownLinkPolicy.action(for: url)
    }

    @Test("Absolute web and mail targets open")
    func absoluteTargetsOpen() {
        #expect(action("https://example.com/a") == .open(URL(string: "https://example.com/a")!))
        #expect(action("http://example.com") == .open(URL(string: "http://example.com")!))
        #expect(action("mailto:a@b.c") == .open(URL(string: "mailto:a@b.c")!))
        #expect(action("tel:+10000000000") == .open(URL(string: "tel:+10000000000")!))
    }

    @Test("A scheme-less file reference is copied instead of silently failing")
    func relativeFileReferencesAreCopied() {
        #expect(action("./src/main.rs") == .copyPath("./src/main.rs"))
        #expect(action("src/main.rs") == .copyPath("src/main.rs"))
        #expect(action("/workspace/a.rs") == .copyPath("/workspace/a.rs"))
        #expect(action("docs/a.rs#L10") == .copyPath("docs/a.rs#L10"))
        #expect(action("/abs/path.rs#L10") == .copyPath("/abs/path.rs#L10"))
    }

    @Test("Targets the client cannot act on stay inert")
    func unactionableTargetsAreIgnored() {
        #expect(action("#section") == .ignore)
        #expect(action("javascript:alert(1)") == .ignore)
        #expect(action("file:///etc/passwd") == .ignore)
    }

    @Test("A path with a colon is not mistaken for an openable scheme")
    func pathLineSuffixIsNotAScheme() {
        // `main.rs` is syntactically a scheme, so the kernel already refuses it.
        // The policy must agree: never hand it to the system as a URL.
        #expect(action("main.rs:12") == .ignore)
    }
}
