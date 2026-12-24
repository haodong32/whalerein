// Thin, thread-safe wrapper over the generated Rust markdown bindings.
//
// The Rust engine already owns the expensive work: it produces a flat arena IR
// on every call and keeps its own bounded highlight cache. This wrapper adds
// the one cache the UI needs — committed message bodies rendered again on every
// transcript scroll — and never lets a streaming intermediate document evict a
// committed one. The wrapper is callable from any thread.

import Foundation
import WhaleReinMobile

enum StreamMarkdownEngine {
    /// NSCache values must be reference types.
    private final class CachedDocument: NSObject {
        let document: MarkdownDocument
        init(_ document: MarkdownDocument) {
            self.document = document
        }
    }

    private static let cache: NSCache<NSString, CachedDocument> = {
        let cache = NSCache<NSString, CachedDocument>()
        cache.countLimit = 128
        return cache
    }()

    private static let lock = NSLock()
    private static var hits = 0
    private static var misses = 0
    private static var warmUpScheduled = false
    private static var warmedUp = false

    /// True once the process-wide Rust engine has initialized its language
    /// registry, so small committed messages can parse synchronously without a
    /// blank first frame.
    static var isWarmedUp: Bool {
        lock.lock()
        defer { lock.unlock() }
        return warmedUp
    }

    /// Initializes the Rust engine and its language registry off the main
    /// thread so the first rendered message never pays the one-time setup cost.
    static func warmUp() {
        lock.lock()
        if warmUpScheduled {
            lock.unlock()
            return
        }
        warmUpScheduled = true
        lock.unlock()
        Task.detached(priority: .utility) {
            _ = parseMarkdown(text: "", options: defaultMarkdownParseOptions())
            lock.lock()
            warmedUp = true
            lock.unlock()
        }
    }

    /// Parses `text`. Repeated calls for the same committed text and options
    /// return the cached document, so a transcript re-render does not re-parse
    /// message bodies.
    static func parse(_ text: String, options: MarkdownParseOptions) -> MarkdownDocument {
        guard !text.isEmpty else {
            return MarkdownDocument(blocks: [], rootIds: [])
        }
        let key = cacheKey(text, options)
        if let cached = cache.object(forKey: key) {
            lock.lock()
            hits += 1
            lock.unlock()
            return cached.document
        }
        let document = parseMarkdown(text: text, options: options)
        // Streaming documents are one-shot: caching them would grow the cache
        // with every token and immediately evict committed bodies.
        if !options.streaming {
            cache.setObject(CachedDocument(document), forKey: key)
        }
        lock.lock()
        warmedUp = true
        misses += 1
        lock.unlock()
        return document
    }

    /// Cache-only lookup. Views use it to render an already-parsed message body
    /// in the same frame instead of waiting for the asynchronous parse hop;
    /// a miss returns nil and the view schedules the parse.
    static func cachedDocument(_ text: String, options: MarkdownParseOptions) -> MarkdownDocument? {
        guard !text.isEmpty else { return nil }
        return cache.object(forKey: cacheKey(text, options))?.document
    }

    /// Convenience entry point for a committed body.
    static func parseCommitted(_ text: String, options: MarkdownParseOptions) -> MarkdownDocument {
        var options = options
        options.streaming = false
        return parse(text, options: options)
    }

    /// Syntax-highlights arbitrary code through the same registry the message
    /// renderer uses. Used by the source-file preview outside the transcript.
    static func highlight(_ code: String, language: String?) -> [MarkdownHighlightSpan] {
        guard !code.isEmpty else { return [] }
        return highlightCode(code: code, language: language)
    }

    /// Cache statistics for tests and diagnostics.
    static func cacheStatistics() -> (hits: Int, misses: Int) {
        lock.lock()
        defer { lock.unlock() }
        return (hits, misses)
    }

    /// Drops every cached document and resets the cache statistics.
    ///
    /// Cached documents are message bodies, and a body belongs to the identity
    /// (Cloud account or paired instance) that was signed in when it was parsed.
    /// Identity-scoped data must not outlive the identity: identity exit and
    /// instance switches call this so a later identity can never be served a
    /// document parsed on behalf of another one. The statistics are reset
    /// alongside the documents so they always describe the current cache
    /// contents; the Rust engine's process-wide warm-up is not identity-scoped
    /// and is left alone.
    static func purgeAll() {
        cache.removeAllObjects()
        lock.lock()
        hits = 0
        misses = 0
        lock.unlock()
    }

    static func resetCacheForTesting() {
        purgeAll()
    }

    /// The cache key must distinguish parse options: a host that disables math
    /// or changes the link allow-list must not receive a stale document.
    ///
    /// The body is hashed instead of embedded in the key: a transcript looks a
    /// document up on every scroll re-render, and interpolating the whole body
    /// into the key would copy it on every lookup and keep that copy alive for
    /// as long as the cache entry exists.
    private static func cacheKey(_ text: String, _ options: MarkdownParseOptions) -> NSString {
        var prefix = options.streaming ? "1" : "0"
        prefix += options.enableMath ? "1" : "0"
        prefix += options.enableTables ? "1" : "0"
        prefix += options.enableTasklists ? "1" : "0"
        prefix += options.enableAlerts ? "1" : "0"
        prefix += options.enableDetails ? "1" : "0"
        prefix += options.enableHighlight ? "1" : "0"
        prefix += "|\(options.enabledLanguages?.joined(separator: ",") ?? "*")"
        prefix += "|\(options.allowedLinkSchemes.joined(separator: ","))"
        prefix += "|\(options.maxNestingDepth)|\(options.maxHighlightBytes)"
        // The prefix stays in the key so option variants stay readable and
        // distinct; the digest only has to separate bodies that share a prefix.
        var payload = Data(prefix.utf8)
        payload.append(contentsOf: text.utf8)
        return "\(prefix)|\(SHA256Digest.hex(payload))" as NSString
    }
}
