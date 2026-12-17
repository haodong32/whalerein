//! Shared corpus loading and deterministic streaming replay for the
//! StreamMarkdown benchmarks.
//!
//! `benches/markdown_bench.rs` includes this module with `mod support;`, and
//! `examples/bench_report.rs` includes it through a `#[path]` attribute. Both
//! entry points therefore replay the fixtures byte-for-byte identically, which
//! is what makes the criterion numbers and the JSON baseline comparable.
//!
//! Synthetic corpus only: the fixtures contain no real user data and no
//! secrets.

#![allow(dead_code)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use stream_markdown_core::{
    DiffHighlighter, HighlightCacheStats, LanguageRegistry, MarkdownBlockKind, MarkdownDocument,
    ParseOptions, StreamMarkdownEngine,
};

/// Typical AI technical answer, ~10 KB.
pub const CHAT_TYPICAL: &str = "chat_typical_10kb.md";
/// 200-step streaming session, replayed as appends of 20-40 bytes.
pub const STREAMING_SESSION: &str = "streaming_session_8kb.md";
/// One dense fenced block per bundled language plus `diff`.
pub const CODE_HEAVY: &str = "code_heavy_30kb.md";
/// 500-level nesting, one >32 KB fence, a 100-row table and 200 currency paragraphs.
pub const ADVERSARIAL: &str = "adversarial_stress.md";

/// Number of appends that replay [`STREAMING_SESSION`].
pub const STREAMING_STEPS: usize = 200;

/// The 17 languages WhaleRein ships through `preset-common`, in report order.
///
/// `tsx` is a second registered id for the TypeScript grammar and is not listed
/// separately, matching the plan's "17 languages + diff" wording.
pub const PRESET_LANGUAGES: [&str; 17] = [
    "rust",
    "swift",
    "typescript",
    "javascript",
    "python",
    "go",
    "c",
    "cpp",
    "java",
    "kotlin",
    "bash",
    "json",
    "toml",
    "yaml",
    "html",
    "css",
    "sql",
];

/// One fixed corpus file.
pub struct Corpus {
    /// File name inside `benches/fixtures`.
    pub name: &'static str,
    /// File contents.
    pub text: String,
}

impl Corpus {
    /// Size of the corpus in UTF-8 bytes.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.text.len()
    }
}

/// Directory holding the fixed corpus.
#[must_use]
pub fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("benches")
        .join("fixtures")
}

/// Read one fixture, panicking with the path when it is missing.
#[must_use]
pub fn load_corpus(name: &str) -> String {
    let path = fixture_dir().join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read benchmark corpus {}: {error}", path.display()))
}

/// Load every corpus in report order.
#[must_use]
pub fn corpora() -> Vec<Corpus> {
    [CHAT_TYPICAL, STREAMING_SESSION, CODE_HEAVY, ADVERSARIAL]
        .into_iter()
        .map(|name| Corpus {
            name,
            text: load_corpus(name),
        })
        .collect()
}

/// Slice a fixture section by its `##` heading.
///
/// Returns everything between the heading line and the next `## ` heading,
/// trimmed. Used to benchmark one hostile construct at a time from the pinned
/// corpus instead of re-authoring it in benchmark code.
///
/// # Panics
///
/// Panics when the fixture does not contain the heading.
#[must_use]
pub fn section<'a>(text: &'a str, heading: &str) -> &'a str {
    let start = text
        .find(heading)
        .unwrap_or_else(|| panic!("fixture is missing the {heading:?} section"))
        + heading.len();
    let rest = &text[start..];
    let end = rest.find("\n## ").unwrap_or(rest.len());
    rest[..end].trim()
}

/// Content of the first fenced block tagged with `language`.
///
/// # Panics
///
/// Panics when the fixture does not contain a matching fence.
#[must_use]
pub fn extract_fence<'a>(text: &'a str, language: &str) -> &'a str {
    let opening = format!("```{language}\n");
    let start = text
        .find(&opening)
        .unwrap_or_else(|| panic!("fixture is missing a ```{language} fence"))
        + opening.len();
    let rest = &text[start..];
    let end = rest
        .find("\n```")
        .unwrap_or_else(|| panic!("fixture's ```{language} fence is not closed"));
    &rest[..end]
}

/// Engine with every grammar this build enables plus the `diff` highlighter.
///
/// With the default feature set the registry only holds `diff`, which keeps the
/// benchmark harness compiling (and `adversarial_guard` meaningful) without
/// `--all-features`.
#[must_use]
pub fn build_engine() -> StreamMarkdownEngine {
    let mut registry = LanguageRegistry::with_enabled_features();
    registry
        .register_custom("diff", &["patch", "udiff"], Arc::new(DiffHighlighter))
        .expect("register the built-in diff highlighter");
    StreamMarkdownEngine::new(registry)
}

/// Default parse options with only the streaming flag applied.
#[must_use]
pub fn parse_options(streaming: bool) -> ParseOptions {
    ParseOptions {
        streaming,
        ..ParseOptions::default()
    }
}

/// Deterministic split of a streamed document into appends of 20-40 bytes.
///
/// Returns the cumulative byte offset after each append; the last offset equals
/// `text.len()`. The replay uses a fixed xorshift seed so the two benchmark entry
/// points agree on every boundary, and the size clamp guarantees every append is
/// between 20 and 40 bytes even where the remaining bytes force the tail higher.
///
/// # Panics
///
/// Panics when the document is empty, not ASCII (byte slices must stay on char
/// boundaries), or too large to cover in `steps` appends of at most 40 bytes.
#[must_use]
pub fn streaming_step_offsets(text: &str, steps: usize) -> Vec<usize> {
    assert!(!text.is_empty(), "streaming corpus must not be empty");
    assert!(steps > 0, "streaming replay needs at least one append");
    assert!(
        text.is_ascii(),
        "the streaming corpus must be ASCII so byte offsets are char boundaries"
    );
    assert!(
        text.len() >= 20 * steps && text.len() <= 40 * steps,
        "a {}-byte corpus cannot be replayed in {steps} appends of 20-40 bytes",
        text.len()
    );

    let mut rng = XorShift64::new(0x5354_5245_414d_4d44); // "STREAMMD"
    let mut offsets = Vec::with_capacity(steps);
    let mut remaining = text.len();
    let mut cursor = 0usize;
    for step in 0..steps {
        let steps_left = steps - step;
        if steps_left == 1 {
            cursor += remaining;
            offsets.push(cursor);
            break;
        }
        // Leave at least 20 bytes for every remaining append, and never demand
        // more than 40 bytes from any remaining append.
        let max_now = remaining - 20 * (steps_left - 1);
        let min_now = remaining.saturating_sub(40 * (steps_left - 1)).max(20);
        let draw = 20 + usize::try_from(rng.next() % 21).unwrap_or(0);
        let size = draw.clamp(min_now, max_now);
        cursor += size;
        offsets.push(cursor);
        remaining -= size;
    }
    assert_eq!(
        offsets.last().copied(),
        Some(text.len()),
        "the replay must cover the whole document"
    );
    offsets
}

/// A 64-bit xorshift PRNG, used only to make the append sizes deterministic.
struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next(&mut self) -> u64 {
        let mut value = self.0;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        self.0 = value;
        value
    }
}

/// Aggregate counters derived from one parse.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DocumentStats {
    /// Every block in the arena.
    pub blocks: usize,
    /// Top-level blocks.
    pub root_blocks: usize,
    /// Inline spans across paragraphs, headings, table cells and summaries.
    pub inline_spans: usize,
    /// Highlight spans across every code block.
    pub highlight_spans: usize,
    /// Fenced code blocks.
    pub code_blocks: usize,
    /// Pipe tables.
    pub tables: usize,
    /// `$$`/`\[` block formulas.
    pub math_blocks: usize,
}

impl DocumentStats {
    /// Count blocks, inline spans and highlight spans in one document.
    #[must_use]
    pub fn of(document: &MarkdownDocument) -> Self {
        let mut stats = Self {
            blocks: document.blocks.len(),
            root_blocks: document.root_ids.len(),
            ..Self::default()
        };
        for block in &document.blocks {
            match &block.kind {
                MarkdownBlockKind::Code { spans, .. } => {
                    stats.code_blocks += 1;
                    stats.highlight_spans += spans.len();
                }
                MarkdownBlockKind::Table { headers, rows, .. } => {
                    stats.tables += 1;
                    stats.inline_spans += headers.iter().map(Vec::len).sum::<usize>();
                    stats.inline_spans += rows.iter().flatten().map(Vec::len).sum::<usize>();
                }
                MarkdownBlockKind::MathBlock { .. } => stats.math_blocks += 1,
                MarkdownBlockKind::Paragraph { inlines }
                | MarkdownBlockKind::Heading { inlines, .. } => {
                    stats.inline_spans += inlines.len();
                }
                MarkdownBlockKind::Details { summary, .. } => {
                    stats.inline_spans += summary.len();
                }
                // Container children are separate arena blocks and are counted
                // by their own iteration; these variants carry no inline spans.
                MarkdownBlockKind::List { .. }
                | MarkdownBlockKind::Quote { .. }
                | MarkdownBlockKind::Rule
                | MarkdownBlockKind::FootnoteDefinition { .. } => {}
            }
        }
        stats
    }
}

/// Maximum container nesting depth reachable from the arena roots.
///
/// The kernel flattens quotes/lists beyond `ParseOptions::max_nesting_depth`, so
/// a hostile 500-level document must report at most the configured cap here.
#[must_use]
pub fn max_container_depth(document: &MarkdownDocument) -> usize {
    fn walk(document: &MarkdownDocument, id: u32, depth: usize, seen: &mut HashSet<u32>) -> usize {
        if !seen.insert(id) {
            return depth;
        }
        let children: Vec<u32> = match &document.blocks[id as usize].kind {
            MarkdownBlockKind::Quote {
                child_block_ids, ..
            }
            | MarkdownBlockKind::Details {
                child_block_ids, ..
            }
            | MarkdownBlockKind::FootnoteDefinition {
                child_block_ids, ..
            } => child_block_ids.clone(),
            MarkdownBlockKind::List { items, .. } => items
                .iter()
                .flat_map(|item| item.child_block_ids.iter().copied())
                .collect(),
            _ => Vec::new(),
        };
        children
            .into_iter()
            .map(|child| walk(document, child, depth + 1, seen))
            .max()
            .unwrap_or(depth)
    }

    let mut seen = HashSet::new();
    document
        .root_ids
        .iter()
        .map(|id| walk(document, *id, 0, &mut seen))
        .max()
        .unwrap_or(0)
}

/// One replay step.
#[derive(Debug, Clone, Copy)]
pub struct StreamingStep {
    /// Zero-based append index.
    pub step: usize,
    /// Append size in bytes (20-40).
    pub appended: usize,
    /// Bytes visible after the append.
    pub end: usize,
    /// Parse duration in nanoseconds.
    pub nanos: u64,
    /// Number of `Code` blocks that are already closed.
    pub closed_code_blocks: usize,
    /// Number of `Code` blocks still open (at most one).
    pub open_code_blocks: usize,
    /// Highlight-cache hits recorded by this parse.
    pub hits: u64,
    /// Highlight-cache misses recorded by this parse.
    pub misses: u64,
    /// Closed code blocks that actually triggered a cache lookup.
    pub closed_lookups: usize,
    /// Open (growing) code blocks that actually triggered a cache lookup.
    pub open_lookups: usize,
    /// Closed code blocks that were served from the cache.
    pub closed_hits: usize,
    /// Closed code blocks seen for the first time in this stream.
    pub new_closed_blocks: usize,
}

/// Deterministic 200-step replay plus the closed-fence cache accounting.
#[derive(Debug, Clone, Default)]
pub struct StreamingAnalysis {
    /// Every step in order.
    pub steps: Vec<StreamingStep>,
    /// Bytes in the final document.
    pub final_bytes: usize,
    /// Blocks in the final document.
    pub final_blocks: usize,
    /// Highlight-cache lookups across the replay.
    pub cache: HighlightCacheStats,
    /// Closed-fence lookups across the replay.
    pub closed_lookups: u64,
    /// Closed-fence cache hits across the replay.
    pub closed_hits: u64,
    /// Distinct closed fences (the only legal misses after warm-up).
    pub first_close_misses: u64,
    /// Index of the last step that closed a fence for the first time.
    pub warmup_step: Option<usize>,
    /// Closed-fence lookups after the warm-up step.
    pub steady_closed_lookups: u64,
    /// Closed-fence cache hits after the warm-up step.
    pub steady_closed_hits: u64,
}

impl StreamingAnalysis {
    /// Closed-fence hit rate after the first close, in `0.0..=1.0`.
    ///
    /// The anti-regression rule (plan section 8.3) requires exactly `1.0`.
    #[must_use]
    pub fn steady_closed_hit_rate(&self) -> f64 {
        if self.steady_closed_lookups == 0 {
            1.0
        } else {
            self.steady_closed_hits as f64 / self.steady_closed_lookups as f64
        }
    }

    /// Closed-fence hit rate across the whole replay, in `0.0..=1.0`.
    #[must_use]
    pub fn closed_hit_rate(&self) -> f64 {
        if self.closed_lookups == 0 {
            0.0
        } else {
            self.closed_hits as f64 / self.closed_lookups as f64
        }
    }

    /// Per-step latencies in nanoseconds.
    #[must_use]
    pub fn step_nanos(&self) -> Vec<u64> {
        self.steps.iter().map(|step| step.nanos).collect()
    }
}

/// Replay one streaming session and measure every append.
///
/// The cache counters are correlated with every highlightable fence in each
/// produced document, so the closed-fence hit rate can be asserted independently
/// of the growing open tail. A growing fence legitimately produces a cache miss
/// on every append because its content hash changes.
///
/// # Caller contract
///
/// Pass an engine whose highlight cache has not seen this document yet (build a
/// fresh `StreamMarkdownEngine` for the replay). The analysis assumes an empty
/// cache so that "seen before in this session" and "cache hit" are the same
/// thing. The corpus keeps fewer than the 256 cache entries, so no eviction can
/// invalidate that assumption.
///
/// # Panics
///
/// Panics when the cache counters contradict the document analysis, which would
/// mean the kernel violated its fence cache guarantee.
pub fn replay_streaming(
    engine: &StreamMarkdownEngine,
    text: &str,
    options: &ParseOptions,
) -> StreamingAnalysis {
    assert!(
        options.streaming,
        "the replay requires streaming parse options"
    );
    let offsets = streaming_step_offsets(text, STREAMING_STEPS);
    let mut analysis = StreamingAnalysis::default();
    let mut seen: HashSet<String> = HashSet::new();
    let mut previous_end = 0usize;
    let mut final_document = MarkdownDocument::default();
    engine.reset_cache_stats();

    for (step, end) in offsets.iter().copied().enumerate() {
        let before = engine.cache_stats();
        let started = std::time::Instant::now();
        let document = engine.parse_markdown(&text[..end], options);
        let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let after = engine.cache_stats();
        let hits = after.hits.saturating_sub(before.hits);
        let misses = after.misses.saturating_sub(before.misses);

        let mut expected_hits = 0u64;
        let mut expected_misses = 0u64;
        let mut closed_code_blocks = 0usize;
        let mut open_code_blocks = 0usize;
        let mut closed_lookups = 0usize;
        let mut open_lookups = 0usize;
        let mut closed_hits = 0usize;
        let mut new_closed_blocks = 0usize;
        for block in &document.blocks {
            if let MarkdownBlockKind::Code {
                language,
                content,
                is_closed,
                ..
            } = &block.kind
            {
                if !*is_closed {
                    open_code_blocks += 1;
                } else {
                    closed_code_blocks += 1;
                }
                if !is_highlightable(engine, options, language.as_deref(), content) {
                    continue;
                }
                let cached = !seen.insert(closed_cache_key(engine, language.as_deref(), content));
                if cached {
                    expected_hits += 1;
                } else {
                    expected_misses += 1;
                }
                if *is_closed {
                    closed_lookups += 1;
                    if cached {
                        closed_hits += 1;
                    } else {
                        new_closed_blocks += 1;
                    }
                } else {
                    open_lookups += 1;
                }
            }
        }

        assert_eq!(
            hits, expected_hits,
            "step {step}: the parse reported {hits} cache hits, but {expected_hits} code-block \
             keys had been looked up before; a growing fence must not be served from the cache"
        );
        assert_eq!(
            misses, expected_misses,
            "step {step}: the parse reported {misses} cache misses, but {expected_misses} \
             code-block keys were new"
        );

        analysis.steps.push(StreamingStep {
            step,
            appended: end - previous_end,
            end,
            nanos,
            closed_code_blocks,
            open_code_blocks,
            hits,
            misses,
            closed_lookups,
            open_lookups,
            closed_hits,
            new_closed_blocks,
        });
        previous_end = end;
        final_document = document;
    }

    analysis.final_bytes = text.len();
    analysis.final_blocks = final_document.blocks.len();
    analysis.cache = engine.cache_stats();
    analysis.closed_lookups = analysis
        .steps
        .iter()
        .map(|step| u64::try_from(step.closed_lookups).unwrap_or(u64::MAX))
        .sum();
    analysis.closed_hits = analysis
        .steps
        .iter()
        .map(|step| u64::try_from(step.closed_hits).unwrap_or(u64::MAX))
        .sum();
    analysis.first_close_misses = analysis
        .steps
        .iter()
        .map(|step| u64::try_from(step.new_closed_blocks).unwrap_or(u64::MAX))
        .sum();
    analysis.warmup_step = analysis
        .steps
        .iter()
        .filter(|step| step.new_closed_blocks > 0)
        .map(|step| step.step)
        .max();
    let steady_from = analysis.warmup_step.map_or(0, |step| step + 1);
    analysis.steady_closed_lookups = analysis
        .steps
        .iter()
        .filter(|step| step.step >= steady_from)
        .map(|step| u64::try_from(step.closed_lookups).unwrap_or(u64::MAX))
        .sum();
    analysis.steady_closed_hits = analysis
        .steps
        .iter()
        .filter(|step| step.step >= steady_from)
        .map(|step| u64::try_from(step.closed_hits).unwrap_or(u64::MAX))
        .sum();
    analysis
}

/// Whether the kernel would highlight this fence; mirrors `Builder::highlight_block`.
fn is_highlightable(
    engine: &StreamMarkdownEngine,
    options: &ParseOptions,
    language: Option<&str>,
    content: &str,
) -> bool {
    if !options.enable_highlight {
        return false;
    }
    if content.len() > usize::try_from(options.max_highlight_bytes).unwrap_or(usize::MAX) {
        return false;
    }
    let Some(language) = language else {
        return false;
    };
    let Some(canonical) = engine.registry().canonical(language) else {
        return false;
    };
    if let Some(whitelist) = &options.enabled_languages {
        let permitted = whitelist.iter().any(|wanted| {
            wanted.eq_ignore_ascii_case(canonical)
                || engine.registry().canonical(wanted) == Some(canonical)
        });
        if !permitted {
            return false;
        }
    }
    true
}

/// Cache key used by the analysis: canonical language plus code content.
fn closed_cache_key(
    engine: &StreamMarkdownEngine,
    language: Option<&str>,
    content: &str,
) -> String {
    let canonical = language
        .and_then(|language| engine.registry().canonical(language))
        .unwrap_or("");
    format!("{canonical}\u{1f}{content}")
}

/// Nearest-rank percentile over unsorted nanosecond samples.
///
/// # Panics
///
/// Panics when `samples` is empty or `percentile` is outside `0.0..=100.0`.
#[must_use]
pub fn percentile_nanos(samples: &[u64], percentile: f64) -> u64 {
    assert!(!samples.is_empty(), "percentiles need at least one sample");
    assert!(
        (0.0..=100.0).contains(&percentile),
        "percentile must be within 0..=100"
    );
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let rank = ((percentile / 100.0) * sorted.len() as f64).ceil().max(1.0) as usize;
    sorted[rank.min(sorted.len()) - 1]
}

/// One scenario summary in milliseconds.
#[derive(Debug, Clone, Copy, Default)]
pub struct LatencySummary {
    /// Number of measured iterations.
    pub samples: usize,
    /// Smallest observed latency.
    pub min_ms: f64,
    /// 50th percentile.
    pub p50_ms: f64,
    /// 95th percentile.
    pub p95_ms: f64,
    /// 99th percentile.
    pub p99_ms: f64,
    /// Arithmetic mean.
    pub mean_ms: f64,
    /// Largest observed latency.
    pub max_ms: f64,
}

impl LatencySummary {
    /// Summarise nanosecond samples into millisecond percentiles.
    ///
    /// # Panics
    ///
    /// Panics when `samples` is empty.
    #[must_use]
    pub fn from_nanos(samples: &[u64]) -> Self {
        assert!(
            !samples.is_empty(),
            "latency summaries need at least one sample"
        );
        let count = samples.len();
        let total: u128 = samples.iter().map(|sample| u128::from(*sample)).sum();
        let min = samples.iter().copied().min().unwrap_or(0);
        let max = samples.iter().copied().max().unwrap_or(0);
        Self {
            samples: count,
            min_ms: nanos_to_ms(min),
            p50_ms: nanos_to_ms(percentile_nanos(samples, 50.0)),
            p95_ms: nanos_to_ms(percentile_nanos(samples, 95.0)),
            p99_ms: nanos_to_ms(percentile_nanos(samples, 99.0)),
            mean_ms: nanos_to_ms(u64::try_from(total / count as u128).unwrap_or(u64::MAX)),
            max_ms: nanos_to_ms(max),
        }
    }
}

/// Convert nanoseconds to milliseconds.
#[must_use]
pub fn nanos_to_ms(nanos: u64) -> f64 {
    (nanos as f64) / 1_000_000.0
}
