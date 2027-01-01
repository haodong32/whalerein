# stream-markdown-core

StreamMarkdown's pure-Rust kernel: CommonMark + GFM parsing into a flat arena IR
plus a pluggable syntax-highlighting dispatcher.

The crate has **no UI, no IO, no network, no business logic and no `tokio`**. It
produces semantics only; colours, fonts, spacing, localisation, clipboard and
navigation stay in the platform components (iOS `StreamMarkdown`, Android
`:stream-markdown-compose`, WhaleRein host adapters). License: `MIT OR
Apache-2.0`.

## Quick start

```rust
use std::sync::Arc;
use stream_markdown_core::{
    DiffHighlighter, LanguageRegistry, ParseOptions, StreamMarkdownEngine,
};

// `preset-common` registers the bundled rubricator lexers; hosts can also
// register any `CustomHighlighter` themselves.
let mut registry = LanguageRegistry::with_enabled_features();
registry.register_custom("diff", &["patch", "udiff"], Arc::new(DiffHighlighter))?;

let engine = StreamMarkdownEngine::new(registry);
let document = engine.parse_markdown(text, &ParseOptions::default());
let spans = engine.highlight_code("fn main() {}", Some("rust"));
```

`crates/core` (the WhaleRein UniFFI bridge) uses
`LanguageRegistry::with_enabled_features()` with the `preset-common` feature
instead of registering lexers by hand.

## Frozen public contract

The names, fields and semantics below are frozen for the Rust kernel, the
UniFFI projection and both mobile components:

- `ParseOptions` (defaults: `streaming = false`, all `enable_* = true`,
  `enabled_languages = None`, link schemes `http`/`https`/`mailto`,
  `max_nesting_depth = 16`, `max_highlight_bytes = 32_768`).
- `MarkdownDocument { blocks, root_ids }`, `MarkdownBlock { stable_id, kind }`,
  `MarkdownBlockKind`, `MarkdownListItem`, `InlineSpan`, `InlineKind`,
  `InlineStyle`, `InlineLink`, `AlertKind`, `TableAlignment`.
- `HighlightSpan { start, end, kind }`: `start`/`end` are **UTF-8 byte offsets**
  into the highlighted code; spans are ordered and never overlap.
- `HighlightKind`: 19 semantic slots (`Keyword`, `Type`, `Function`, `Method`,
  `Property`, `Variable`, `Parameter`, `String`, `Escape`, `Number`,
  `Constant`, `Comment`, `Operator`, `Punctuation`, `Attribute`, `Tag`,
  `DiffAdd`, `DiffDelete`, `DiffHunk`).
- `CustomHighlighter`, `DiffHighlighter`, `LanguageRegistry`,
  `StreamMarkdownEngine`, `StreamMarkdownError`.

### Kernel semantics

- **Arena IR.** Containers address children through `child_block_ids` / `items`;
  renderers resolve ids recursively and tolerate either ordering. The kernel
  never builds recursive enums, which keeps the UniFFI projection legal.
- **`stable_id = hash(kind_tag, content_hash, occurrence_index)`.** Ids are
  unique per document, duplicate blocks (several `---`, repeated paragraphs)
  stay distinct, and appending to a stream's tail never renames an
  already-settled block. Mutable tails (child lists, list item counts, table body
  rows, `is_closed`) are excluded from the content hash for exactly that reason.
- **Nesting cap.** Quotes/lists/footnote definitions nested beyond
  `max_nesting_depth` (default 16) are flattened into sibling blocks, so a
  500-level `>` chain cannot overflow either stack.
- **Streaming.** `is_closed == false` only for the trailing, unterminated fence /
  math block and only when `streaming == true`. A trailing unclosed `$$` or `\[`
  becomes `MathBlock { is_closed: false }` with its partial LaTeX; an unclosed
  `$$` followed by a blank line does **not** swallow later paragraphs.
- **Fenced code.** `language` keeps the raw first info-string token (case
  preserved); renderers lower-case only for lookup. Unknown or filtered
  languages yield empty `spans`, never an error.
- **Math.** `$...$` / `$$...$$` are handled by `pulldown-cmark`
  (`ENABLE_MATH`), whose whitespace rules keep `$100`, `$50 - $80` and
  `price $5` out of math. `\(...\)` / `\[...\]` are rewritten to the dollar
  equivalents by the source pre-pass, which skips fenced and indented code
  (including blocks nested in blockquotes and list items), inline code and raw
  HTML blocks. It also leaves the non-prose inline slots where `\(`/`\[` are
  CommonMark backslash escapes or literal HTML text: link/image destinations
  and titles, reference definitions, autolinks, and inline raw-HTML
  tags/attributes (including incomplete destinations/titles in streaming
  frames). Real math in link labels or around a tag still rewrites.
- **Links/images.** `InlineLink.allowed` is `false` for any scheme outside
  `allowed_link_schemes` (so `javascript:`, `file:`, `data:` are rejected);
  scheme-less destinations (relative, anchor, protocol-relative) carry no
  arbitrary protocol and are allowed. Images only expose `alt` + `url`; the
  kernel never fetches anything.
- **Alerts.** `[!NOTE]`/`[!TIP]`/`[!IMPORTANT]`/`[!WARNING]`/`[!CAUTION]` on a
  quote's first line become `Quote.alert` with the marker stripped; inline
  markers stay literal text, matching GitHub.
- **Details.** A top-level `<details><summary>…</summary>…</details>` becomes a
  recursive `Details` block; prose on the same line before or after it is kept
  as paragraph text. A `<details>` nested in a blockquote, list item (including
  indented or lazy continuation lines), footnote definition or raw HTML block
  stays literal raw HTML in that container and is never hoisted. Any other raw
  HTML is passed through as safe text, and `<br>`/`<br/>`/`<br />` become
  `InlineKind::HardBreak` (including table cells).
- **Highlight cache.** Bounded LRU (default 256 entries **and 16 MiB**) keyed by
  `(canonical language, xxh3_64(code))`, O(1) operations, exposed through
  `StreamMarkdownEngine::cache_stats()` / `reset_cache_stats()` /
  `cache_capacity()`. The byte budget is the real memory bound and matches the
  math raster cache: an entry is accounted for its span-buffer capacity
  (`size_of::<HighlightSpan>()` per retained span), both key strings and fixed
  entry/map metadata, and the least recently used entries are evicted until the
  budget fits. One entry larger than the whole budget is kept alone until newer
  data needs room. Streaming a document re-highlights closed code blocks from
  the cache, so the hit rate for closed blocks is 100 %.
- **Thread safety.** `StreamMarkdownEngine` is `Send + Sync`; rubricator's
  `Lexer` handles are `&'static` and `Send + Sync`, so highlighting is
  lock-free apart from the bounded cache.

## Features

Default: `["highlight", "math"]`. **No lexer is compiled by default**; a host
opts into the languages it ships.

| Feature | Meaning |
| --- | --- |
| `highlight` | Pluggable highlight dispatch. |
| `math` | `$`/`$$`/`\(...\)`/`\[...\]` math parsing and IR. |
| `lang-lexer` | Internal: enables the bundled rubricator backend (every `lang-*` turns it on). |
| `lang-rust` | rubricator `rust` lexer |
| `lang-swift` | rubricator `swift` lexer |
| `lang-typescript` | rubricator `typescript` plus JSX data for `tsx` |
| `lang-javascript` | rubricator `javascript` lexer |
| `lang-python` | rubricator `python` lexer |
| `lang-go` | rubricator `go` lexer |
| `lang-c` | rubricator `c` lexer |
| `lang-cpp` | rubricator `cpp` lexer |
| `lang-java` | rubricator `java` lexer |
| `lang-kotlin` | rubricator `kotlin` lexer |
| `lang-bash` | rubricator `bash` lexer |
| `lang-json` | rubricator `json` lexer |
| `lang-toml` | rubricator `toml` lexer |
| `lang-yaml` | rubricator `yaml` lexer |
| `lang-html` | rubricator `html` lexer |
| `lang-css` | rubricator `css` lexer |
| `lang-sql` | rubricator `sql` lexer |
| `preset-common` | all 17 languages above; what WhaleRein ships |

## Lexer notes

The bundled backend is [rubricator](https://crates.io/crates/rubricator) 0.7,
Pygments' lexers compiled to Rust. The dependency is pinned to `=0.7.0` because
the generated token tables are the crate's compatibility surface; each `lang-*`
feature enables exactly one lexer, and `lang-typescript` also enables
rubricator's JSX data because `tsx` is registered from it.

- **Token mapping.** Pygments token names map onto `HighlightKind` through a
  longest-prefix table (`Keyword.Type` → `Type`, `Name.Function` → `Function`,
  `Literal.String` → `String`, `Comment.Preproc` → `Attribute`, …). A bare
  `Name`, `Text`, `Whitespace` and `Error` stay unclassified, matching Pygments'
  default style. `Method` and `Parameter` therefore have no bundled producer;
  they remain available for host highlighters.
- **Offsets.** `HighlightSpan` stays a UTF-8 byte range into the caller's code.
  rubricator normalises input as Pygments does (drops a leading BOM, folds
  CRLF/CR into LF); the backend maps those offsets back so spans always slice
  the original string, including comments whose token carries the line end.
- **Aliases.** The registry keeps its own alias table (`rs`, `ts`, `jsx`, …), so
  `canonical()` results are unchanged from the previous tree-sitter build.

## Verification

Run from the worktree root:

```bash
cargo test -p stream-markdown-core                       # default features, zero lexers
cargo test -p stream-markdown-core --all-features        # 17 lexers + tsx + diff
cargo clippy -p stream-markdown-core --all-targets --all-features -- -D warnings
cargo fmt -p stream-markdown-core --check
cargo llvm-cov -p stream-markdown-core --all-features --summary-only
```

Line coverage of the crate is ≥ 95 % with `--all-features` (gate: 90 %).

## Benchmarks and performance baseline

The crate ships a fixed, synthetic corpus plus two benchmark entry points that
share `benches/support/mod.rs`, so the 200-append streaming replay and every
corpus byte are identical between them.

| Fixture | Size | Purpose |
| --- | ---: | --- |
| `benches/fixtures/chat_typical_10kb.md` | ~10 KB | Typical AI technical answer: headings, nested lists, 3 multi-language fences, 2 tables, 10 formulas |
| `benches/fixtures/streaming_session_8kb.md` | ~7.4 KB | Replayed as exactly 200 appends of 20–40 bytes; 2 closed fences, 1 growing open fence, 5 formulas |
| `benches/fixtures/code_heavy_30kb.md` | ~30 KB | One dense fence per bundled language (17) plus a unified diff |
| `benches/fixtures/adversarial_stress.md` | ~341 KB | 500-level quote chain, 500-level nested list, >40 KB single fence, 100-row table, 200 currency paragraphs |

```bash
# Compile only (fast CI gate).
cargo bench -p stream-markdown-core --all-features --no-run

# Criterion groups: parse_cold, parse_streaming_step, highlight_per_language,
# adversarial_guard. Add --features preset-common (or --all-features) for the
# lexer numbers; the default build only benchmarks the lexer-less path.
cargo bench -p stream-markdown-core --all-features

# Stable JSON baseline (release profile: the AC-2 budgets are release numbers).
cargo run --release -p stream-markdown-core --features preset-common \
    --example bench_report -- --out .local-docs/acceptance/stream-markdown-baseline.json
```

`bench_report` records host OS/arch/CPU/cores, git revision and dirty flag,
crate version and enabled features, per-corpus cold-parse P50/P95/P99, streaming
per-step percentiles, closed-fence cache hit rates, IR block/span counts and an
AC-2 verdict block. `--gate` makes it exit non-zero when a budget is missed.

AC-2 budgets enforced by the report: `chat_typical_10kb.md` cold parse P95
≤ 3 ms, streaming single-step P95 ≤ 0.5 ms, closed-fence cache hit rate after
first close = 100 %, >32 KB fence skip ≤ 2 ms, 500-level flattening ≤ 5 ms.

Anti-regression rule (plan section 8.3): after any `pulldown-cmark`,
`rubricator`, lexer or IR/cache change, rerun `bench_report` and diff it
against the committed baseline. A **20 % regression** on the critical scenarios
(chat cold parse, streaming step P95) or a closed-fence hit rate **below
100 %** blocks the merge. See [docs/stream-markdown.md](../../docs/stream-markdown.md)
for the full suite, the layer-2/3 on-device benchmarks and the extraction guide.
