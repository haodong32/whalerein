// What the transcript can actually do with one Markdown link target.
//
// The StreamMarkdown kernel marks a link "allowed" by scheme policy, which is
// not the same question as "openable by this client": a scheme-less reference
// (`./src/main.rs`, `/workspace/a.rs#L10`) is allowed because it cannot hand an
// arbitrary handler to a URL, but the client cannot read a Host path and
// `UIApplication.open` silently refuses a URL without a scheme. The component
// only renders what the host handler says it can act on, so the decision lives
// here instead of falling through to the environment's system action.

import Foundation

/// What a tap on one Markdown link should do.
enum MarkdownLinkAction: Equatable {
    /// Hand an absolute URL to the OS.
    case open(URL)
    /// A workspace reference the client cannot open. The text is still useful,
    /// so the tap copies it instead of doing nothing.
    case copyPath(String)
    /// Nothing the client can do with this target.
    case ignore
}

enum MarkdownLinkPolicy {
    /// Schemes the system can hand to another application. Deliberately
    /// matches the kernel's default allow-list so a link the renderer made
    /// tappable never resolves to a handler the client is unwilling to invoke.
    static let openableSchemes: Set<String> = ["http", "https", "mailto", "tel"]

    /// Resolve one link target.
    ///
    /// A scheme-less target that starts with `#` is an in-document anchor; this
    /// renderer has no anchor navigation, so it stays inert.
    static func action(for url: URL) -> MarkdownLinkAction {
        if let scheme = url.scheme?.lowercased(), !scheme.isEmpty {
            return openableSchemes.contains(scheme) ? .open(url) : .ignore
        }
        let reference = url.relativeString
        guard !reference.isEmpty, !reference.hasPrefix("#") else { return .ignore }
        return .copyPath(reference)
    }
}
