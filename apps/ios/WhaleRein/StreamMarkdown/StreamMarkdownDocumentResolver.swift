// Parse state and pure document selection for `StreamMarkdownView`.
//
// The view file only renders; the request, the request-tagged parse result and
// the precedence rules live here so they stay testable without hosting SwiftUI
// and the `*View.swift` file stays inside its line budget.

import WhaleReinMobile

/// One `text:` parse request. The request is captured alongside the resulting
/// document so the view can tell a current result from a stale one.
struct StreamMarkdownParseRequest: Equatable {
    let text: String
    let isStreaming: Bool
}

/// A parsed document paired with the request that produced it.
struct StreamMarkdownParsedDocument: Equatable {
    let request: StreamMarkdownParseRequest
    let document: MarkdownDocument
}

/// Pure document selection for `StreamMarkdownView`. Keeping the precedence in
/// one testable place prevents a stale asynchronous parse from outliving its
/// input text or from beating a committed document that is already available
/// in the engine cache.
enum StreamMarkdownDocumentResolver {
    /// The document the view should render right now.
    ///
    /// Precedence: host override, empty body, committed document resolved for
    /// this render, then the previous parse while it can only be a prefix of
    /// the current body.
    static func displayedDocument(
        text: String,
        isStreaming: Bool,
        override: MarkdownDocument?,
        immediate: MarkdownDocument?,
        parsed: StreamMarkdownParsedDocument?
    ) -> MarkdownDocument? {
        if let override {
            return override
        }
        // Empty input must clear the previous message immediately instead of
        // leaving the last parsed document on screen.
        if text.isEmpty {
            return MarkdownDocument(blocks: [], rootIds: [])
        }
        // A host-provided, cached or synchronous committed document always
        // reflects the current text, so it outranks any asynchronous result.
        if let immediate {
            return immediate
        }
        guard let parsed else { return nil }
        // A parse for exactly this request is current in both directions.
        if parsed.request.text == text, parsed.request.isStreaming == isStreaming {
            return parsed.document
        }
        // Otherwise retain the previous document only while it is a prefix of
        // the current body, so an unrelated message is never shown. Streaming
        // work is the only case that can cross a render-mode change: a growing
        // stream keeps its last parse across the ~30 Hz throttle, and a large
        // final body that ends a stream keeps its last streaming parse until
        // the asynchronous committed parse lands. Dropping that prefix there
        // collapses the message to zero height for the parse's duration.
        guard text.hasPrefix(parsed.request.text),
              isStreaming || parsed.request.isStreaming
        else {
            return nil
        }
        return parsed.document
    }
}
