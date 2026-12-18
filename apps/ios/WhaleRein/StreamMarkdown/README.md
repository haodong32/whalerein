# `StreamMarkdown` (iOS)

An independently extractable SwiftUI renderer for the StreamMarkdown arena IR.
The Rust kernel (`crates/stream-markdown-core`, bound through
`WhaleReinMobile`) owns parsing and syntax-highlight dispatch; this directory
owns layout, folding, selection, copy and accessibility, and **no WhaleRein
business state**.

License: `MIT OR Apache-2.0`.

## Layering

| Layer | Location | Responsibility |
| --- | --- | --- |
| Parser + highlighter | `crates/stream-markdown-core` | CommonMark/GFM, math, alerts, details, arena IR, 17 languages + `diff` |
| Binding | `WhaleReinMobile` (generated from `crates/core/uniffi.toml`) | `MarkdownDocument`, `MarkdownBlock`, `MarkdownHighlightSpan`, … |
| This component | `apps/ios/WhaleRein/StreamMarkdown/` | SwiftUI rendering of that IR |

The component never imports `AppStateBridge`, `L10n`, `PlatformPasteboard`,
`TimelineItem`, `AppRouter` or any `Presentation/*Model`. `WhaleReinMobile` is
allowed because it is the IR transport, not application state. The thin host
adapter (`Views/MarkdownView.swift`) injects WhaleRein's localized copy,
pasteboard and UI-test identifiers through `StreamMarkdownConfiguration`.

## Files

| File | Responsibility |
| --- | --- |
| `StreamMarkdownView.swift` | Entry point. `text:` parses off the main thread and coalesces token-rate updates to ~30 Hz while `isStreaming`; `document:` renders a pre-parsed IR. |
| `StreamMarkdownDocumentResolver.swift` | Parse request/result types plus the pure document-selection precedence (override, empty clear, committed cache hit, retained streaming prefix) used by the entry point and its unit tests. |
| `StreamMarkdownArena.swift` | Bounds-checked arena view, recursion `visited` set, render depth limit, per-document accessibility ordinals. |
| `InlineTextBuilder.swift` | Flattens `InlineSpan`s into `AttributedString` (bold/italic/strikethrough, code, inline math, links, breaks, footnote refs). |
| `CodeBlockView.swift` | Header, line-number gutter, wrap/scroll toggle, >25-line fold, per-line diff tints, full-screen reader with selection, copy. |
| `MarkdownTableView.swift` | Per-column alignment, horizontal scroll inside the table only, >30-row fold, `<br>` cell breaks. |
| `MathBlockView.swift` | Block formula scroll/copy; inline formulas composite into text with baseline offset; nil renderer degrades to monospaced LaTeX. |
| `MarkdownBlockExtrasView.swift` | Lists (ordered markers, task checkboxes, per-depth bullets), quotes, GitHub alerts, `<details>`, footnote definitions, rules, images (alt text only). |
| `StreamMarkdownCodeLines.swift` | Line splitting/caching, diff-line classification, pasteboard abstraction. |
| `MathRenderer.swift` | `MathRenderer` seam plus `SwiftMathRenderer` behind `#if canImport(SwiftMath)` with a bounded per-`(latex, size, appearance)` cache. |
| `StreamMarkdownTheme.swift` | 19 semantic syntax colors for light/dark, fonts, spacing, diff tints. |
| `StreamMarkdownConfiguration.swift` | Fold thresholds, line numbers, math renderer, custom code-block slot, fallback highlighter, callbacks, accessibility identifiers, localized copy, `MarkdownParseOptions`. |
| `StreamMarkdownEngine.swift` | Thread-safe wrapper over the generated bindings plus an `NSCache` of committed documents so scrolling a transcript does not re-parse message bodies. |

## Usage

```swift
import SwiftUI
// WhaleReinMobile provides MarkdownParseOptions / MarkdownBlock / …

// 1. Let the component parse an incoming (possibly streaming) string:
StreamMarkdownView(text: messageBody, isStreaming: true)

// 2. Or parse yourself and hand over the IR:
StreamMarkdownView(document: document)

// 3. Configure the seams once per screen:
var configuration = StreamMarkdownConfiguration()
configuration.mathRenderer = SwiftMathRenderer()
configuration.copy.codeBlockTitle = localizedCodeTitle
configuration.accessibilityIdentifier = { role, ordinal in
    let name: String
    switch role {
    case .codeHeader: name = "code.header"
    case .codeCopy: name = "code.copy"
    case .codeCopied: name = "code.copied"
    case .table: name = "markdown.table"
    }
    return "\(messageId)-\(name)-\(ordinal)"
}
configuration.onOpenLink = { url in openURL(url) }
```

`StreamMarkdownConfiguration.parseOptions` defaults to the kernel defaults
(`max_nesting_depth = 16`, `max_highlight_bytes = 32_768`); the component only
overrides `streaming` per render.

## Streaming behavior

- The `text:` entry point re-parses the whole accumulated document, but at most
  every 33 ms while `isStreaming`; the final document skips the throttle.
- Committed message bodies are cached by content key, so a scroll re-render does
  not re-parse them and an intermediate streamed document can never evict a
  committed one.
- A cached or synchronous committed document always outranks an asynchronous
  parse, and empty input clears the previous document instead of leaving the
  last message on screen. A growing stream keeps its previous prefix parse
  visible across the ~30 Hz throttle, and a large final body that ends a stream
  keeps its last streaming prefix parse until the asynchronous committed parse
  lands, so the message never collapses to zero height. A committed document
  always wins once the engine cache has one.
- A committed cache hit is already resolved by the view's first-frame path, so
  the parse task skips the `@State` write that would re-render an identical
  document; an asynchronous parse only stores state when the result differs.
- A trailing open fence/math block (`is_closed == false`) renders as a live
  block; the engine's bounded highlight LRU means closed fences cost nothing on
  later steps (measured closed-fence hit rate after first close: 100 %).
- An unterminated `$$` or a half-written table row degrades to plain text, never
  to a crash or a blank frame.

## Accessibility

- Every block/inline formula exposes the raw LaTeX as `accessibilityLabel`.
- `<details>` summaries that contain formulas carry the same raw-LaTeX label;
  decorative ordered/unordered list markers are hidden from VoiceOver, task
  labels are localized, and language-less code headers announce their plain
  text value instead of repeating the code title.
- Allowed links on image alt text and inline math stay interactive; linked math
  falls back to linked LaTeX text because an image-backed formula cannot carry
  a link.
- The host-supplied `accessibilityIdentifier` keeps the existing
  `code.copy.*`, `code.header.*`, `markdown.table.*` UI-test identifiers.
- Dynamic Type drives fonts through `@ScaledMetric`; formula caches key on font
  size and appearance, so light/dark and type-size changes re-render exactly.
- Images are never fetched; only the alt text is exposed.

## Tests

The component is covered by the app's unit-test target
(`apps/ios/WhaleReinTests`):

```bash
# Full hermetic unit run (includes these suites):
./repo test ios-unit

# Focused run: pass explicit Swift Testing suite identifiers. The repo's
# `--only StreamMarkdown` prefix matches no suite name and runs zero cases.
xcodebuild test -project apps/ios/WhaleRein.xcodeproj -scheme WhaleRein \
  -destination 'platform=iOS Simulator,name=iPhone 18 Pro' \
  -only-testing:WhaleReinTests/StreamMarkdownEngineTests \
  -only-testing:WhaleReinTests/StreamMarkdownBlockTests \
  -only-testing:WhaleReinTests/StreamMarkdownInlineTests \
  -only-testing:WhaleReinTests/StreamMarkdownCodeLineLayoutTests \
  -only-testing:WhaleReinTests/StreamMarkdownDocumentSelectionTests \
  -only-testing:WhaleReinTests/CodeHighlighterTests \
  -only-testing:WhaleReinTests/MathRendererTests \
  -only-testing:WhaleReinTests/MarkdownTableTests \
  CODE_SIGNING_ALLOWED=NO
```

`StreamMarkdownEngineTests`, `StreamMarkdownBlockTests`, `StreamMarkdownInlineTests`,
`StreamMarkdownDocumentSelectionTests` (pure document precedence, large-body
stream-end retention and cache-hit write avoidance), `CodeHighlighterTests`,
`StreamMarkdownCodeLineLayoutTests` (pure code-line layout), `MathRendererTests` and
the migrated `MarkdownTableTests` cover parsing handoff, arena resolution, inline
flattening, document precedence, code line layout, diff tints, math fallback and
table alignment.

`StreamMarkdownBenchmarkTests` is the plan section 8.2 layer 2 on-device benchmark
suite (UniFFI parse round-trip, Rust highlighting, 100-step streaming reparse,
inline composition and the SwiftMath cold/warm cache) using `XCTClockMetric` and
`XCTMemoryMetric`. It is gated behind `WHALEREIN_STREAM_MARKDOWN_BENCHMARKS=1`
(`XCTSkipUnless`), so normal unit runs stay fast:

```bash
TEST_RUNNER_WHALEREIN_STREAM_MARKDOWN_BENCHMARKS=1 xcodebuild test \
  -project apps/ios/WhaleRein.xcodeproj -scheme WhaleRein \
  -destination 'platform=iOS Simulator,name=iPhone 18 Pro' \
  -only-testing:WhaleReinTests/StreamMarkdownBenchmarkTests \
  CODE_SIGNING_ALLOWED=NO -resultBundlePath /tmp/stream-markdown-bench.xcresult
```

The kernel-side performance baseline lives in
[`docs/stream-markdown.md`](../../../../docs/stream-markdown.md).

## Extracting this directory into a standalone package

1. Create a repository with `Package.swift`; copy this directory to
   `Sources/StreamMarkdown/`.
2. Add the generated Swift bindings as a `StreamMarkdownCore` target (or binary
   target from `WhaleReinMobile.xcframework`) so the module name does not clash
   with this target.
3. Keep the `#if canImport(SwiftMath)` guard and declare `SwiftMath` as a
   package dependency; the component must still build without it.
4. Drop the host adapter (`MarkdownView.swift`): a standalone consumer uses
   `StreamMarkdownView(text:)` / `StreamMarkdownView(document:)` directly.
5. The only remaining host inputs are the four callbacks in
   `StreamMarkdownConfiguration` plus `StreamMarkdownCopy`; both have English
   defaults.

See [`docs/stream-markdown.md`](../../../../docs/stream-markdown.md) for the
cross-platform extraction guide and the performance baseline.
