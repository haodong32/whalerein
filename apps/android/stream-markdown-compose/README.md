# `:stream-markdown-compose`

An independently publishable Jetpack Compose Material 3 renderer for the
StreamMarkdown arena IR. The Rust kernel parses Markdown and computes syntax
highlight spans; this module renders that IR and owns no parsing, no business
logic and no WhaleRein dependency.

## Zero host dependencies

`build.gradle.kts` depends only on the Compose BOM, Compose UI, foundation and
Material 3 (plus JUnit for unit tests). It does **not** depend on `:app`,
`:state`, `:core-bridge` or any `com.whalerein.*` artifact, so it can be forked
into a standalone repository without touching the app.

Parsing is injected by the host through `com.whalerein.streammarkdown.model.MarkdownParser`.
WhaleRein's adapter (`:app`, `RustMarkdownParser`) maps the generated UniFFI
`Markdown*` records into this module's platform-neutral IR; that adapter must
never move into this module.

The `text` entry point parses on `Dispatchers.Default`, never in composition, and
keeps the previous document on screen while the next parse is in flight (a host
parser may build expensive state, e.g. a syntax-highlight registry). The
`document` entry point is synchronous by design for hosts that parse elsewhere.
The app warms the Rust engine off the main thread once (idempotent
`RustMarkdownParser.warmUp()`).

## Usage

```kotlin
StreamMarkdown(text = messageBody)                     // host parser via LocalMarkdownParser
StreamMarkdown(text = streamingText, isStreaming = true) // ~30 Hz coalesced updates
StreamMarkdown(document = preParsedDocument)           // host parsed off the main thread

// Provide one parser for a whole screen:
CompositionLocalProvider(LocalMarkdownParser provides hostParser) { ... }
```

`StreamMarkdownConfig` carries the parser seam, fold thresholds (25 code lines /
30 table rows), line-number and selection toggles, copy/link callbacks, a custom
code-block slot, a fallback highlighter and all visible copy (English defaults;
hosts localize by passing `StreamMarkdownCopy`).

## Math

The module ships **no** math engine. Formulas render through the host-supplied
`MathRenderer`; when none is configured — or the LaTeX is invalid/streaming — they
degrade to selectable monospace raw LaTeX (`MathFallbackPolicy`), with
`contentDescription = latex` for TalkBack. In WhaleRein today formulas therefore
render as monospaced text; a host can inject any renderer via
`StreamMarkdownConfig.mathRenderer` without changing this module.

JLaTeXMath was evaluated for this component and rejected: its Android repackage
is GPL-2.0 (see `.local-docs/acceptance/android-math-poc.md` for the AGP 9.5/R8 PoC
and license evidence). A host that accepts a math engine's license implements
`MathRenderer` outside this module.

## Behavior guarantees

- Flat arena resolution tolerates forward ids, breaks cycles and caps recursion
  (`ArenaResolver`).
- Code blocks: strictly aligned line numbers, wrap/scroll toggle, >25-line fold,
  per-line diff tints, full-screen selection dialog, copy, custom slot.
- Tables: per-column alignment via a measured custom layout, only the table
  scrolls horizontally, >30-row fold.
- Formula blocks scroll horizontally on their own; long-press copies raw LaTeX.
- Inline formulas/code use `InlineTextContent`; paragraphs containing inline math
  are not wrapped in `SelectionContainer` (selection across inline content would
  crash), pure-text paragraphs remain selectable.
- Highlight spans arrive as UTF-8 byte offsets and are mapped to UTF-16 indices
  with a pure-ASCII fast path and an O(n) multibyte table (`HighlightSpanMapper`);
  no drift for CJK or emoji.

## Tests

```bash
./apps/android/gradlew -p apps/android :stream-markdown-compose:testDebugUnitTest --console=plain
```

JVM-only: no emulator, Android SDK resources or backend needed. Covers byte→char
mapping (ASCII/Chinese/emoji/mixed), diff line tints, IR + inline model building,
arena resolution (cycles/forward refs/depth/bad ids), fold boundaries and math
degrade rules.

## Benchmarks

Three layers are planned for this component; only layers 1 and 3 (JVM part) run in
this repository today.

| Layer | What | Status |
| --- | --- | --- |
| 1. Kernel microbenchmarks | `crates/stream-markdown-core/benches` (Criterion + `bench_report`) | Implemented by the Rust kernel task; separate crate. |
| 3a. JVM mapping/regression guards | `HighlightSpanMapperBenchmarkTest` in this module | Implemented here; runs in the ordinary JVM unit suite. |
| 2/3b. Device-side frame benchmarks | Android `:benchmark` Macrobenchmark module on a physical device / device farm (`android-performance` repo target) | **Not implemented / not runnable here** — no `apps/android/benchmark` module and no device attached; see `.local-docs/acceptance/android-performance-note.md`. |

The JVM layer is deliberately non-flaky: it warms up (10 iterations), takes the
best of 15 measured runs, asserts only generous relative/absolute bounds, and prints
one `[stream-markdown-bench]` line per check so an acceptance run can quote numbers:

- pure-ASCII vs CJK/emoji code of identical UTF-16 length (500 spans each):
  ASCII byte→char mapping must not be more than 2× the multibyte path and both
  stay below a 2 µs/char ceiling;
- a synthetic 200-block / 2400-span arena mapped through the IR →
  `AnnotatedString`/inline-model path, asserting a 5 s ceiling and exact text /
  span-offset correctness (ASCII fast path must be drift-free);
- `ArenaResolver` on a deep (40 quotes) + wide (400 roots) arena with a cycle
  guard, asserting a 2 s ceiling.

What the JVM layer does **not** cover: frame timing, recomposition counts, scroll
stability, list-jump behaviour, 16 ms frame budget on a real device, or GPU text
rasterisation. Those need the device-farm layer and are explicitly not claimed.
