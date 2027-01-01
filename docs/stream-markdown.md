# StreamMarkdown

StreamMarkdown is the streaming Markdown renderer that WhaleRein's iOS and
Android clients share. It is split into a pure Rust kernel and two thin native
renderers, with a hard boundary that lets all three be extracted into standalone
open-source packages (`MIT OR Apache-2.0`) without touching WhaleRein business
logic.

It exists because the previous per-platform parsers could not deliver math,
syntax highlighting, code-block interaction and deep nesting at streaming token
rates with identical semantics on both clients.

| Component | Path | Language | Owns |
| --- | --- | --- | --- |
| Kernel | [`crates/stream-markdown-core`](../crates/stream-markdown-core/README.md) | Rust | CommonMark/GFM parsing, math, alerts, `<details>`, arena IR, syntax-highlight dispatch, bounded highlight cache |
| FFI bridge | [`crates/core/src/ffi/markdown.rs`](../crates/core/src/ffi/markdown.rs) | Rust + UniFFI 0.29 | Process-wide engine assembled with the 17-language preset + `diff`; maps kernel IR to the generated `Markdown*` records |
| iOS component | [`apps/ios/WhaleRein/StreamMarkdown`](../apps/ios/WhaleRein/StreamMarkdown/README.md) | SwiftUI | Layout, folding, selection, full-screen code reader, math rendering seam, accessibility |
| Android component | [`apps/android/stream-markdown-compose`](../apps/android/stream-markdown-compose/README.md) | Jetpack Compose M3 | Same responsibilities in Compose; parser injected through a `LocalMarkdownParser` seam |

The native components contain **no Markdown parser, no business state, no
networking and no `whalerein-*` dependency**. They render the kernel's IR and
integrate host services (localization, pasteboard, navigation, OAuth) through
callbacks.

## Architecture

```mermaid
flowchart TD
    subgraph Kernel["crates/stream-markdown-core (pure Rust)"]
        PRE["pre-pass: details + \\(...\\) / \\[...\\] outside code and raw HTML"] --> CM["pulldown-cmark CommonMark + GFM + math"]
        CM --> ARENA["arena builder: stable_id, nesting cap, alerts/details"]
        ARENA --> REG["LanguageRegistry: rubricator lexers + CustomHighlighter"]
        REG --> LRU["bounded LRU keyed by (canonical language, xxh3_64(code))"]
        LRU --> IR["MarkdownDocument: flat blocks + root_ids"]
    end

    IR --> FFI["UniFFI projection (WhaleReinMobile / corebridge)"]
    FFI --> IOS["SwiftUI StreamMarkdownView"]
    FFI --> AND["Compose StreamMarkdown"]

    HOST["Host adapters: WhaleRein copy, pasteboard, link handler, a11y ids"]
    HOST -. injected callbacks .-> IOS
    HOST -. injected callbacks .-> AND
```

The kernel has no UI, no IO, no network, no `tokio` and no `whalerein-*`
dependency. It does not decide colours, fonts, thresholds or copy; those live in
`StreamMarkdownTheme` / `StreamMarkdownConfig` on each platform.

## The arena IR

`MarkdownDocument` is a flat arena:

```rust
pub struct MarkdownDocument { pub blocks: Vec<MarkdownBlock>, pub root_ids: Vec<u32> }
pub struct MarkdownBlock { pub stable_id: u64, pub kind: MarkdownBlockKind }
```

- **Flat, not recursive.** Containers (`Quote`, `List`, `Details`,
  `FootnoteDefinition`) reference children by `u32` arena index. UniFFI cannot
  project recursive enums, and a flat arena also keeps rendering iterative.
  Renderers resolve ids with a bounds check, a `visited` set and a depth cap.
- **Stable identity.** `stable_id = hash(kind_tag, content_hash,
  occurrence_index)`. Mutable tails — child id lists, item counts, table body
  rows, `is_closed` — are excluded from the hash, so an append to the streaming
  tail never renames an already settled block. Duplicate blocks (`---`,
  repeated paragraphs) stay distinct.
- **Flat inline spans.** `InlineSpan { kind, style, link }` expresses code
  inside a link, bold inline math and similar combinations without nesting.
- **Highlight spans are UTF-8 byte offsets** into the code string, in 19 frozen
  semantic classes. Android maps them to UTF-16 indices with a fast ASCII path
  and an O(n) table; iOS builds an `AttributedString`.
- **Degradation, not errors.** Parsing never fails: an unknown language yields
  empty `spans`, a raw-HTML construct becomes safe text, an oversized fence is
  rendered but not highlighted, and a trailing open fence/math block carries
  `is_closed = false` instead of swallowing later text.
- **Details and math scope.** Only a top-level `<details>` becomes a `Details`
  block; one nested in a blockquote, list item, footnote definition or raw HTML
  block stays literal raw HTML in its container. The source pre-pass that
  extracts top-level details and rewrites math skips fenced, indented and inline
  code and raw HTML blocks (including code blocks nested in blockquotes and list
  items). The LaTeX rewrite also leaves non-prose inline slots verbatim, where
  `\(`/`\[` are CommonMark backslash escapes or literal HTML text rather than
  math: link/image destinations and titles (`[x](…/a\(b\))` keeps the URL
  `…/a(b)`), reference definitions, autolinks (`<https://…/a\(b\)>`), and inline
  raw-HTML tags/attributes (`<a title="\(x\)">`); this includes incomplete
  destinations/titles in streaming frames. Real math in link labels (`[a \(x\) b](u)`)
  or outside a tag still rewrites. Extraction classifies those protected ranges across the whole
  document, so a summary or body sees the same boundaries as the CommonMark
  pass: a 4-space-indented `<summary>` directly after a lone `<details>` line
  remains the label rather than indented code, and a line whose text starts
  with a fence-like prefix is not hoisted (it stays ordinary Markdown instead of
  leaking the internal placeholder). A `<details>` preceded only by inline raw
  HTML on the same line still hoists, with its placeholder kept out of the
  surrounding HTML block.

Frozen names and semantics are documented in the
[kernel README](../crates/stream-markdown-core/README.md#frozen-public-contract).

Parse behaviour is controlled by `ParseOptions`:

| Option | Default | Meaning |
| --- | --- | --- |
| `streaming` | `false` | Mark the trailing open block with `is_closed = false` |
| `enable_math` / `enable_tables` / `enable_tasklists` / `enable_alerts` / `enable_details` / `enable_highlight` | `true` | Feature switches |
| `enabled_languages` | `None` | Runtime allow-list; `None` allows every registered language |
| `allowed_link_schemes` | `http`, `https`, `mailto` | `javascript:` / `file:` / `data:` are exposed with `allowed = false` |
| `max_nesting_depth` | `16` | Deeper quotes/lists are flattened into sibling blocks |
| `max_highlight_bytes` | `32_768` | Larger fences skip highlighting entirely |

## Streaming model

The host re-parses the whole accumulated Markdown for each visible update; it
does not keep a mutable parser state across appends. That is deliberate:

- Every intermediate prefix is itself a legal document, so a half-written fence,
  table row or formula degrades to text instead of failing.
- Appends are coalesced to ~30 Hz on both clients, and the final document skips
  the throttle.
- Parsing is linear and cheap (see the performance model below); the expensive
  part would be re-running the lexer over already closed fences. The kernel
  prevents that with a bounded LRU keyed by `(canonical language, xxh3_64(code))`
  with a 16 MiB byte budget (matching the math raster cache) in addition to its
  256-entry cap, so a closed fence is highlighted once and then served from
  cache on every later append. Entries are accounted for their retained span
  buffer (`Vec::capacity()` × `size_of::<HighlightSpan>()`), both key strings
  and fixed entry/map metadata; least-recently-used entries are evicted until
  the budget fits, and a single entry larger than the budget is kept alone
  until newer data needs room. The growing tail fence legitimately misses on
  every append because its content hash changes.
- Linearity also holds for hostile marker runs, not only ordinary prose: the
  builder derives the trailing-block flag once per event list, maintains the
  nesting depth incrementally, and classifies a line's thematic-break/setext
  suffixes once instead of rescanning them per container marker. An 80k-marker
  nested list line (~160 KB) parses in ~14 ms on the reference host; before
  those three fixes the same line took ~15–17 s (40 KB took ~1 s), while a
  320 KB flat-list control stayed at ~25–28 ms. The deterministic scaling guard
  `parser::tests::deeply_nested_markers_do_linear_work` covers 20k nested list
  and quote markers, the flat-list control and streaming prefixes.
- The HTML/details pre-pass and LaTeX rewriting are linear as well. The details
  pre-pass tracks the open-element stack incrementally (the topmost paragraph
  in button scope, each tag name's open positions, and the topmost
  button-scope boundary) and binary-searches the sorted inline-code spans for
  each `<details` candidate, instead of rescanning the stack per tag or every
  earlier span per candidate. An 80k nested `<details>` document
  (`<details>`×80k + `</details>`×80k, 1.52 MB) parses in ~99 ms on the
  reference host; before the fix 8k took ~1.2 s, 32k took ~19 s and 80k was
  projected at ~2 minutes. Nested `<div>`/`<p>`/unmatched-close variants
  dropped from 9.8–14.2 s to 4–14 ms, and the cross-line inline-code case from
  ~0.5 s at 64k to ~7.6 ms. The cross-line inline-code window is cached per
  paragraph/block on the scanner and stops at the block-aware paragraph end
  (blank line, heading, fence, HTML block, new container/list item), so the
  `<details>` pre-pass no longer rebuilds it for every line of a long paragraph
  (`` "`a <details>\n".repeat(n) `` was quadratic: ~2 s at 16k lines / 208 KB and
  ~8.3 s at 32k lines / 416 KB). Inline-code pairing itself is bounded to the
  same paragraph window: a literal stray backtick in one paragraph never pairs
  with a literal stray backtick in another, so later `<details>` blocks, LaTeX
  delimiters and a still-open streaming fence keep their structure. The details
  close index protects inline-code spans per paragraph chunk for the same
  reason. Long backslash runs are handled by checking the
  delimiter byte before counting the preceding run in the LaTeX rewrite and by
  testing for a standalone `$` before the parity check: 80k backslashes
  (~80 KB) parse in ~2 ms (previously ~1.1 s; 160 KB was ~4.5 s). The
  deterministic guard
  `parser::tests::hostile_html_and_backslash_prepasses_do_linear_work` asserts
  linear work counters for the six details repros (including the multi-line
  cross-line window), backslash runs with math on and off, and the
  cross-line inline-code window scan;
  `tests/adversarial_input.rs::html_details_and_backslash_runs_parse_without_quadratic_stall`
  is the generous 32k/80k wall-clock backstop, including the 16k-line
  multi-line cross-line window case.
- `stable_id` keeps the already settled blocks identified between frames, which
  is what lets SwiftUI `ForEach` and Compose `key` avoid visual jumps.

## Performance model and benchmarks

The kernel owns the whole performance budget of parsing and highlighting; the
native renderers own text layout. Plan section 8 defines the fixed suite.

### Acceptance budgets (AC-2)

> Both tables below were recorded with the tree-sitter highlighter. The
> rubricator swap only changes `code_heavy_30kb.md` cold parse (its 18 fences
> highlight faster) and the per-language throughput figures below; chat,
> streaming, adversarial and flattening rows are unaffected. A quiet-host
> re-record is still pending.

| Scenario | Budget |
| --- | --- |
| `chat_typical_10kb.md` cold parse | P95 ≤ 3 ms |
| `streaming_session_8kb.md` single streaming step (cache hit for closed fences) | P95 ≤ 0.5 ms |
| Closed-fence cache hit rate after first close (200-step session) | 100 % |
| `> 32 KB` single code block highlight skip | total ≤ 2 ms |
| 500-level nesting flattening, no stack overflow | ≤ 5 ms |

### Fixed corpus

All fixtures live in
[`crates/stream-markdown-core/benches/fixtures/`](../crates/stream-markdown-core/benches/fixtures)
and contain synthetic text only — no user data, no secrets.

| Fixture | Size | Contents |
| --- | ---: | --- |
| `chat_typical_10kb.md` | ~10 KB | Typical AI technical answer: headings, nested lists, 3 multi-language code blocks, 2 tables, 10 formulas |
| `streaming_session_8kb.md` | ~7.4 KB | Replayed as exactly 200 appends of 20–40 bytes; 2 closed fences, 1 growing unclosed fence, 5 formulas |
| `code_heavy_30kb.md` | ~30 KB | One dense fence per bundled language (17) plus a unified diff |
| `adversarial_stress.md` | ~341 KB | 500-level quote chain, 500-level nested list, a >40 KB single fence, a 100-row table, 200 currency paragraphs |

The 200 streaming appends are generated deterministically by
`benches/support/mod.rs` (fixed xorshift seed, 20–40 byte clamp), and the same
module backs both benchmark entry points, so the replay is bit-identical.

The AC-2 adversarial fixture stops at 500 nesting levels, which is too shallow
to expose per-marker rescans. Deeper marker runs are pinned by the
deterministic scaling guard in
[`crates/stream-markdown-core/src/parser/mod.rs`](../crates/stream-markdown-core/src/parser/mod.rs)
(`deeply_nested_markers_do_linear_work`): it parses 20k nested list and quote
markers, a flat-list control and 5k/10k/20k streaming prefixes, and asserts
that the event-suffix, nesting-depth and thematic/setext work counters stay
linear in the input length rather than relying on wall time. Rendering and
flattening output is unchanged (the same block counts as before the fix).

The fixture also has no nested `<details>` chain or long backslash run, so
those hostile shapes are pinned by the deterministic work-counter guard
`hostile_html_and_backslash_prepasses_do_linear_work` and the 32k/80k
anti-stall test
`html_details_and_backslash_runs_parse_without_quadratic_stall` rather than by
an unenforced AC-2 row. The details and backslash fixes leave block counts
unchanged (for example the 80k nested-`<details>` repro still yields 9 blocks,
the nested `<div>` and `<p>` repros 2, and the cross-line inline-code and
backslash repros 1).

### Layer 1: kernel benchmarks

```bash
# Compile the harness only (CI-friendly):
cargo bench -p stream-markdown-core --all-features --no-run

# Statistical report (Criterion):
cargo bench -p stream-markdown-core --all-features

# Structured baseline (JSON, stable field order):
cargo run --release -p stream-markdown-core --features preset-common \
    --example bench_report -- --out .local-docs/acceptance/stream-markdown-baseline.json
```

The Criterion harness `benches/markdown_bench.rs` has four groups:

| Group | Measures |
| --- | --- |
| `parse_cold` | Full parse of every corpus with an empty highlight cache (`--all-features` includes every bundled lexer) |
| `parse_streaming_step` | The 200-step replay; asserts and prints the closed-fence cache hit rate |
| `highlight_per_language` | Per-language throughput (MB/s) for the 17 preset languages plus `diff`, cold cache, reusing the rubricator lexer handles |
| `adversarial_guard` | 500-level quote/list flattening, >32 KB highlight skip, full adversarial corpus; asserts depth caps, span counts and no stack overflow |

The JSON report is the machine-diffable baseline used by CI. It records host
OS/arch/CPU/cores, git revision and dirty flag, crate version and build
features, per-corpus P50/P95/P99, streaming per-step percentiles, cache hit
rates, IR block/span counts and an explicit AC-2 `pass`/`fail` block. Pass
`--gate` to make the example exit non-zero when an AC-2 budget is missed.

### Recorded baseline

The first baseline is recorded at
`.local-docs/acceptance/stream-markdown-baseline.json` (a working artifact; the
repository keeps `.local-docs/` untracked, so a fresh checkout must regenerate
it with the command below). It was recorded with
`cargo run --release -p stream-markdown-core --features preset-common --example bench_report`
on a 10-core Apple M5 (macOS aarch64, rustc 1.100.0). The JSON records the host
load average at measurement time, the batch methodology and the raw min/max, so
a run on a busy machine is identifiable. This is a shared development
workstation, not a dedicated benchmark host: repeated invocations varied by
more than 2× in P95, so the numbers below are representative of an idle host and
a loaded host can show a false regression. Re-record the baseline on the CI
machine before enforcing the 20 % rule there.

A second run is kept for comparison at
`.local-docs/acceptance/stream-markdown-baseline-load-annotated.json`. It was
recorded while the shared host carried a 1-minute load average of 44.9 (on 10
cores); under that load the table below moves to chat cold P95 2.75 ms,
streaming step P95 0.71 ms and nested-list flattening P95 7.96 ms while the
closed-fence hit rate stays at 100 %. The misses are scheduler contention, not a
kernel regression — the same binary produced the figures below when the host was
quiet. A reproducible quiet-host re-run is currently blocked on this shared
workstation, which is why the load average and the selection methodology are
part of the JSON schema instead of being assumed.

| Scenario | P50 | P95 | P99 | Budget |
| --- | ---: | ---: | ---: | --- |
| `chat_typical_10kb.md` cold parse | 0.350 ms | 0.388 ms | 0.426 ms | P95 ≤ 3 ms |
| `streaming_session_8kb.md` single step | 0.017 ms | 0.164 ms | 0.201 ms | P95 ≤ 0.5 ms |
| `streaming_session_8kb.md` cold parse | 0.262 ms | 0.290 ms | 0.319 ms | – |
| `code_heavy_30kb.md` cold parse (18 fences) | 3.681 ms | 3.767 ms | 3.800 ms | – |
| `adversarial_stress.md` full parse | 2.474 ms | 2.522 ms | 2.529 ms | – |
| 500-level quote flattening | 0.108 ms | 0.113 ms | 0.117 ms | P95 ≤ 5 ms |
| 500-level nested list flattening | 1.964 ms | 1.996 ms | 2.007 ms | P95 ≤ 5 ms |
| >32 KB fence highlight skip | 0.030 ms | 0.030 ms | 0.030 ms | P95 ≤ 2 ms |

Closed-fence cache: **100 % after first close** (348 hits / 350 closed-fence lookups, 2 first-close misses, warm-up at step 34 of 200); overall 200-step cache lookups hit 348/391 (the growing tail fence misses by design).

IR size: `chat_typical_10kb.md` → 50 blocks / 174 inline spans / 452 highlight spans; `adversarial_stress.md` → 746 blocks / 3927 inline spans / 0 highlight spans (the 40 KB fence is skipped), with depth flattened to 16 for both 500-level chains.

Highlight throughput (P50, fresh cache, 1.6-1.7 KB per block, one baseline run):
the 17 rubricator lexers range from 39.4 to 80.0 MiB/s, up from 3.0-16.7 MiB/s
with the previous tree-sitter engine, while the line-based `diff` highlighter
runs no parser at
all and reaches 2320 MiB/s. Per language (MiB/s): bash 53.1, c 39.4, cpp 46.8,
css 54.2, diff 2319.7, go 48.1, html 74.1, java 48.7, javascript 48.2, json 80.0,
kotlin 47.9, python 66.1, rust 59.8, sql 66.5, swift 63.9, toml 50.5,
typescript 45.7, yaml 39.5. These are single-figure samples from a shared host: treat them as
relative, not as absolute throughput guarantees.

### Layers 2 and 3: on-device benchmarks

Plan section 8.2 also specifies on-device layers:

- **iOS** `XCTClockMetric` / `XCTMemoryMetric` over the UniFFI round trip,
  inline text building, math rendering and a 100-step streaming refresh.
- **Android** JVM micro-benchmarks for `HighlightSpanMapper` (ASCII vs CJK/emoji
  UTF-8→UTF-16 mapping) and `:core-bridge` round trips, plus device frame-time
  checks under the explicit `android-performance` suite.

Those layers need a running simulator/emulator or device. The kernel baseline
above is the layer the repository currently gates on: it runs on every machine,
in seconds, with no device farm.

## Highlight engine

The bundled engine is rubricator (Pygments' lexers compiled to Rust). Token
classes follow Pygments rather than tree-sitter captures: bare identifiers,
`Text` and punctuation-adjacent structural tokens may stay uncoloured, and
YAML/JSON keys and values have their own classes. The kernel README documents the
token-to-`HighlightKind` table and the byte-offset mapping.

## Anti-regression rule (plan section 8.3)

Every upgrade of `pulldown-cmark`, `rubricator`, any bundled lexer or math
engine, and every change to the IR or the highlight cache, must be followed by a
rerun of `bench_report` and a diff against the committed baseline.

**Red lines — both must hold before merging:**

1. A critical scenario (`chat_typical_10kb.md` cold parse,
   `streaming_session_8kb.md` streaming P95) must not regress by more than
   **20 %** against the baseline.
2. The closed-code-block cache hit rate must stay at **100 %**. Anything below
   100 % means the streaming path re-highlighted an already closed fence and
   invalidates the whole performance model, regardless of the latency numbers.

`bench_report --gate` enforces the AC-2 budgets; the 20 % comparison is a
`bench_report`-to-`bench_report` diff (`jq` is enough because field order and
units are stable).

## Extracting the components into standalone packages

The plan calls for publishing the kernel and both renderers as independent
open-source packages. The boundary is already in place; extraction is
mechanical.

### Kernel crate

1. Copy `crates/stream-markdown-core` to a new repository. It has no
   `whalerein-*` dependency, no `tokio`, no network, `#![forbid(unsafe_code)]`,
   `publish = false` (flip it), and `license = "MIT OR Apache-2.0"` (the
   rubricator lexer tables it compiles also carry BSD-2-Clause and Unicode-3.0
   notices; see the crate README).
2. Keep the default feature set lexer-less (`default = ["highlight", "math"]`)
   so consumers opt into the lexers they ship. `preset-common` is the
   convenience preset WhaleRein uses.
3. Ship the fixed corpus and both benchmark entry points
   (`benches/markdown_bench.rs`, `examples/bench_report.rs`) so consumers can
   compare against the published baseline. MSRV is Rust 1.94.

### FFI bridge

`crates/core/src/ffi/markdown.rs` stays host-owned: it registers the 17
languages (plus the `tsx` mode) and `diff`, stores the engine in a
process-wide `OnceLock`, and maps
the kernel IR into the generated records. A standalone consumer points the
same UniFFI component at its own host crate and renames the generated module
(`StreamMarkdownCore` instead of `WhaleReinMobile`) to avoid a Swift module
clash with the renderer package.

### iOS renderer

Copy `apps/ios/WhaleRein/StreamMarkdown/` into an SPM package's
`Sources/StreamMarkdown/`, add the generated bindings as a `StreamMarkdownCore`
target, keep `SwiftMath` behind `#if canImport(SwiftMath)`, and delete the thin
host adapter. Only the four `StreamMarkdownConfiguration` callbacks plus
`StreamMarkdownCopy` remain as host inputs. See the
[iOS README](../apps/ios/WhaleRein/StreamMarkdown/README.md#extracting-this-directory-into-a-standalone-package).

### Android renderer

`apps/android/stream-markdown-compose` depends only on Compose BOM/UI/Material 3
and JUnit; parsing is injected through `com.whalerein.streammarkdown.model.MarkdownParser`
(`LocalMarkdownParser` CompositionLocal). A standalone consumer supplies its own
parser adapter and `MathRenderer`. JLaTeXMath was evaluated and rejected for
bundling because its Android repackage is GPL-2.0, so the module ships the
interface plus a selectable monospace fallback while the app injects the
RaTeX-backed `RustMathRenderer`.

`stream-markdown-math` uses RaTeX (MIT) and embeds the KaTeX fonts it ships
(SIL OFL-1.1); distributions of the app must keep those notices. The texts ship in
[`THIRD-PARTY-NOTICES.md`](../THIRD-PARTY-NOTICES.md) and in both app bundles.

### What must not move into the standalone packages

- WhaleRein `AppState`/`TimelineItem` state, `AppStateBridge`, `L10n`,
  `PlatformPasteboard`, `AppRouter`.
- UniFFI/JNA transport in the Android renderer module (it stays in `:app` /
  `:core-bridge`).
- Host-specific accessibility identifiers and copy; both are injected.

## Verification

Run from the worktree root:

```bash
cargo test  -p stream-markdown-core --all-features
cargo clippy -p stream-markdown-core --all-targets --all-features -- -D warnings
cargo fmt    -p stream-markdown-core --check
cargo bench  -p stream-markdown-core --all-features --no-run
cargo run --release -p stream-markdown-core --features preset-common \
             --example bench_report -- --out /tmp/stream-markdown-report.json
```

For the component-level suites see the [kernel README](../crates/stream-markdown-core/README.md),
the [iOS README](../apps/ios/WhaleRein/StreamMarkdown/README.md) and the
[Android README](../apps/android/stream-markdown-compose/README.md).
