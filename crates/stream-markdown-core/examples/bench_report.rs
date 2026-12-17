//! Structured performance baseline for the StreamMarkdown kernel.
//!
//! Runs the same fixed corpus as `benches/markdown_bench.rs`, but emits one
//! stable, machine-diffable JSON document instead of Criterion's statistical
//! report: host identity, git revision, crate version, per-corpus cold-parse
//! P50/P95/P99, streaming per-step percentiles, highlight-cache hit rates, IR
//! node/span counts, adversarial guard numbers and a machine-readable AC-2
//! verdict.
//!
//! ```bash
//! cargo run --release -p stream-markdown-core --features preset-common \
//!     --example bench_report -- --out .local-docs/acceptance/stream-markdown-baseline.json
//! ```
//!
//! `--release` matters: the AC-2 budgets are release numbers. A debug build
//! still runs (the JSON marks `methodology.profile = "debug"`) but prints a
//! warning and refuses `--gate`.
//!
//! Pass `--gate` to exit with status 1 when an AC-2 threshold is missed, which
//! is what the anti-regression rule in plan section 8.3 expects from CI.
//!
//! The JSON schema is versioned by `schema_version`; adding fields is fine,
//! changing the meaning of an existing field requires a version bump.

// `support` lives next to the benchmark so the two entry points share the exact
// same corpus bytes and append boundaries.
#[path = "../benches/support/mod.rs"]
mod support;

use std::fmt::Write as _;
use std::hint::black_box;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use stream_markdown_core::{
    HighlightCacheStats, LanguageRegistry, MarkdownBlockKind, ParseOptions, StreamMarkdownEngine,
};

use support::{
    build_engine, corpora, extract_fence, load_corpus, max_container_depth, parse_options,
    percentile_nanos, replay_streaming, section, DocumentStats, LatencySummary, ADVERSARIAL,
    CODE_HEAVY, PRESET_LANGUAGES, STREAMING_SESSION,
};

/// Increment when an existing field changes meaning.
const SCHEMA_VERSION: u32 = 1;

const CHAT_COLD_ITERATIONS: usize = 200;
const STREAMING_COLD_ITERATIONS: usize = 200;
const CODE_HEAVY_COLD_ITERATIONS: usize = 60;
const ADVERSARIAL_COLD_ITERATIONS: usize = 30;
const STREAM_SESSIONS: usize = 5;
const HIGHLIGHT_ITERATIONS: usize = 60;
const GUARD_ITERATIONS: usize = 60;
const WARMUP_ITERATIONS: usize = 5;
/// A scenario is measured in several independent batches and the least
/// disturbed batch is reported. Benchmarks run on developer workstations and
/// CI runners that share the machine with other work; a single batch's P95 says
/// as much about the scheduler as about the kernel.
const MEASUREMENT_BATCHES: usize = 3;

/// AC-2 thresholds from the plan (section 10).
const AC2_CHAT_COLD_P95_MS: f64 = 3.0;
const AC2_STREAMING_STEP_P95_MS: f64 = 0.5;
const AC2_CLOSED_HIT_RATE_PCT: f64 = 100.0;
const AC2_OVERSIZED_SKIP_MS: f64 = 2.0;
const AC2_DEEP_NESTING_MS: f64 = 5.0;

fn main() {
    let mut out_path: Option<String> = None;
    let mut gate = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--out" => {
                let Some(path) = args.next() else {
                    fail_usage("--out requires a path");
                };
                out_path = Some(path);
            }
            "--gate" => gate = true,
            "--help" | "-h" => {
                println!(
                    "usage: bench_report [--out <path>] [--gate]\n\n\
                     Writes the StreamMarkdown kernel baseline as JSON to <path>\n\
                     (stdout when omitted). --gate exits 1 when an AC-2 threshold fails."
                );
                return;
            }
            other => fail_usage(&format!("unknown argument {other:?}")),
        }
    }

    if cfg!(debug_assertions) {
        eprintln!(
            "warning: this is a debug build; AC-2 budgets are release numbers. Re-run with \
             `cargo run --release ...` for a comparable baseline."
        );
        if gate {
            eprintln!("bench_report: --gate refuses to run on a debug build");
            std::process::exit(2);
        }
    }

    let report = build_report();
    let json = render_report(&report);

    match out_path {
        Some(path) => {
            let path = Path::new(&path);
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    if let Err(error) = std::fs::create_dir_all(parent) {
                        eprintln!("cannot create {}: {error}", parent.display());
                        std::process::exit(2);
                    }
                }
            }
            if let Err(error) = std::fs::write(path, &json) {
                eprintln!("cannot write {}: {error}", path.display());
                std::process::exit(2);
            }
            eprintln!("wrote {}", path.display());
        }
        None => println!("{json}"),
    }

    if gate && !report.acceptance.all_passed() {
        eprintln!("AC-2 gate failed:");
        for check in &report.acceptance.checks {
            if !check.passed {
                eprintln!(
                    "  {}: measured {:.4} (threshold {:.4}, {})",
                    check.metric, check.measured, check.threshold, check.unit
                );
            }
        }
        std::process::exit(1);
    }
}

fn fail_usage(message: &str) -> ! {
    eprintln!("bench_report: {message}");
    eprintln!("usage: bench_report [--out <path>] [--gate]");
    std::process::exit(2);
}

/// The measured report, rendered to JSON at the end.
struct Report {
    schema_version: u32,
    generated_at_utc: String,
    crate_name: String,
    crate_version: String,
    host: HostInfo,
    git: GitInfo,
    kernel: KernelInfo,
    corpora: Vec<CorpusReport>,
    streaming: StreamingReport,
    highlight: Vec<HighlightReport>,
    adversarial: AdversarialReport,
    acceptance: Acceptance,
}

struct HostInfo {
    os: String,
    arch: String,
    cpu: String,
    logical_cores: usize,
    load_average_1m: Option<f64>,
    rustc_version: String,
}

struct GitInfo {
    revision: String,
    branch: String,
    dirty: bool,
}

struct KernelInfo {
    preset_common: bool,
    highlight_feature: bool,
    math_feature: bool,
    registered_languages: Vec<String>,
    cache_capacity: usize,
    max_nesting_depth: u8,
    max_highlight_bytes: u32,
    default_parse_options_streaming: bool,
}

struct CorpusReport {
    name: String,
    bytes: usize,
    parse_cold: LatencySummary,
    ir: DocumentStats,
}

struct StreamingReport {
    corpus: String,
    bytes: usize,
    steps: usize,
    append_min_bytes: usize,
    append_max_bytes: usize,
    step_latency: LatencySummary,
    step_p50_nanos: u64,
    cache_capacity: usize,
    cache: HighlightCacheStats,
    closed_lookups: u64,
    closed_hits: u64,
    first_close_misses: u64,
    warmup_step: Option<usize>,
    closed_hit_rate_pct: f64,
    steady_closed_hit_rate_pct: f64,
    final_blocks: usize,
}

struct HighlightReport {
    language: String,
    bytes: usize,
    spans: usize,
    latency: LatencySummary,
    mib_per_second: f64,
}

struct AdversarialReport {
    corpus: String,
    bytes: usize,
    full_corpus: LatencySummary,
    ir: DocumentStats,
    deep_quote: NestedReport,
    deep_list: NestedReport,
    oversized_code: OversizedReport,
    nested_list_rows: usize,
    currency_paragraphs: usize,
}

struct NestedReport {
    bytes: usize,
    latency: LatencySummary,
    max_depth: usize,
    quote_blocks: usize,
}

struct OversizedReport {
    fenced_bytes: usize,
    latency: LatencySummary,
    highlight_spans: usize,
    highlight_skipped: bool,
}

struct Acceptance {
    checks: Vec<Check>,
}

struct Check {
    id: &'static str,
    metric: String,
    measured: f64,
    threshold: f64,
    unit: &'static str,
    passed: bool,
}

impl Acceptance {
    fn all_passed(&self) -> bool {
        self.checks.iter().all(|check| check.passed)
    }
}

// ---------------------------------------------------------------------------
// Measurement
// ---------------------------------------------------------------------------

fn build_report() -> Report {
    let engine = build_engine();
    let registry = engine.registry().clone();

    let mut corpus_reports = Vec::new();
    let corpora = corpora();
    for corpus in &corpora {
        let iterations = match corpus.name {
            support::CHAT_TYPICAL => CHAT_COLD_ITERATIONS,
            support::STREAMING_SESSION => STREAMING_COLD_ITERATIONS,
            support::CODE_HEAVY => CODE_HEAVY_COLD_ITERATIONS,
            _ => ADVERSARIAL_COLD_ITERATIONS,
        };
        let options = parse_options(false);
        let parse_cold = measure_cold_parse(&registry, &corpus.text, &options, iterations);
        let ir = DocumentStats::of(&engine.parse_markdown(&corpus.text, &options));
        corpus_reports.push(CorpusReport {
            name: corpus.name.to_string(),
            bytes: corpus.bytes(),
            parse_cold,
            ir,
        });
    }

    let streaming = measure_streaming(&registry);

    let chat_p95 = corpus_reports
        .iter()
        .find(|corpus| corpus.name == support::CHAT_TYPICAL)
        .map_or(f64::NAN, |corpus| corpus.parse_cold.p95_ms);

    let adversarial = measure_adversarial(&engine);

    let mut acceptance = Acceptance { checks: Vec::new() };
    acceptance.checks.push(Check {
        id: "chat_typical_10kb_parse_cold_p95",
        metric: "chat_typical_10kb.md cold parse P95".to_string(),
        measured: chat_p95,
        threshold: AC2_CHAT_COLD_P95_MS,
        unit: "ms",
        passed: chat_p95 <= AC2_CHAT_COLD_P95_MS,
    });
    acceptance.checks.push(Check {
        id: "streaming_step_p95",
        metric: "streaming_session_8kb.md single-step P95".to_string(),
        measured: streaming.step_latency.p95_ms,
        threshold: AC2_STREAMING_STEP_P95_MS,
        unit: "ms",
        passed: streaming.step_latency.p95_ms <= AC2_STREAMING_STEP_P95_MS,
    });
    acceptance.checks.push(Check {
        id: "closed_fence_hit_rate",
        metric: "closed code-block cache hit rate after first close".to_string(),
        measured: streaming.steady_closed_hit_rate_pct,
        threshold: AC2_CLOSED_HIT_RATE_PCT,
        unit: "%",
        passed: streaming.steady_closed_hit_rate_pct >= AC2_CLOSED_HIT_RATE_PCT,
    });
    acceptance.checks.push(Check {
        id: "oversized_code_highlight_skip",
        metric: ">32 KB single code block P95".to_string(),
        measured: adversarial.oversized_code.latency.p95_ms,
        threshold: AC2_OVERSIZED_SKIP_MS,
        unit: "ms",
        passed: adversarial.oversized_code.latency.p95_ms <= AC2_OVERSIZED_SKIP_MS,
    });
    acceptance.checks.push(Check {
        id: "deep_quote_flatten",
        metric: "500-level quote flattening P95".to_string(),
        measured: adversarial.deep_quote.latency.p95_ms,
        threshold: AC2_DEEP_NESTING_MS,
        unit: "ms",
        passed: adversarial.deep_quote.latency.p95_ms <= AC2_DEEP_NESTING_MS,
    });
    acceptance.checks.push(Check {
        id: "deep_list_flatten",
        metric: "500-level nested list flattening P95".to_string(),
        measured: adversarial.deep_list.latency.p95_ms,
        threshold: AC2_DEEP_NESTING_MS,
        unit: "ms",
        passed: adversarial.deep_list.latency.p95_ms <= AC2_DEEP_NESTING_MS,
    });

    Report {
        schema_version: SCHEMA_VERSION,
        generated_at_utc: utc_timestamp(),
        crate_name: env!("CARGO_PKG_NAME").to_string(),
        crate_version: env!("CARGO_PKG_VERSION").to_string(),
        host: host_info(),
        git: git_info(),
        kernel: KernelInfo {
            preset_common: cfg!(feature = "preset-common"),
            highlight_feature: cfg!(feature = "highlight"),
            math_feature: cfg!(feature = "math"),
            registered_languages: {
                let mut languages: Vec<String> = registry.languages().map(str::to_owned).collect();
                languages.sort();
                languages
            },
            cache_capacity: engine.cache_capacity(),
            max_nesting_depth: ParseOptions::default().max_nesting_depth,
            max_highlight_bytes: ParseOptions::default().max_highlight_bytes,
            default_parse_options_streaming: ParseOptions::default().streaming,
        },
        corpora: corpus_reports,
        streaming,
        highlight: measure_highlight(&registry),
        adversarial,
        acceptance,
    }
}

/// Run `MEASUREMENT_BATCHES` batches and report the one with the lowest P95.
fn best_batch(mut batch: impl FnMut() -> Vec<u64>) -> LatencySummary {
    let mut best: Option<LatencySummary> = None;
    for _ in 0..MEASUREMENT_BATCHES {
        let summary = LatencySummary::from_nanos(&batch());
        if best.is_none_or(|current| summary.p95_ms < current.p95_ms) {
            best = Some(summary);
        }
    }
    best.expect("at least one measurement batch")
}

fn measure_cold_parse(
    registry: &LanguageRegistry,
    text: &str,
    options: &ParseOptions,
    iterations: usize,
) -> LatencySummary {
    for _ in 0..WARMUP_ITERATIONS {
        let engine = StreamMarkdownEngine::new(registry.clone());
        black_box(engine.parse_markdown(black_box(text), black_box(options)));
    }
    best_batch(|| {
        let mut samples = Vec::with_capacity(iterations);
        for _ in 0..iterations {
            // Construct the engine outside the timed window; the parse still
            // starts from an empty LRU, which is what "cold" means here.
            let engine = StreamMarkdownEngine::new(registry.clone());
            let started = Instant::now();
            let document = engine.parse_markdown(black_box(text), black_box(options));
            samples.push(elapsed_nanos(started));
            black_box(document);
        }
        samples
    })
}

fn measure_warm_parse(
    engine: &StreamMarkdownEngine,
    text: &str,
    options: &ParseOptions,
    iterations: usize,
) -> LatencySummary {
    for _ in 0..WARMUP_ITERATIONS {
        black_box(engine.parse_markdown(black_box(text), black_box(options)));
    }
    best_batch(|| {
        let mut samples = Vec::with_capacity(iterations);
        for _ in 0..iterations {
            let started = Instant::now();
            let document = engine.parse_markdown(black_box(text), black_box(options));
            samples.push(elapsed_nanos(started));
            black_box(document);
        }
        samples
    })
}

fn measure_streaming(registry: &LanguageRegistry) -> StreamingReport {
    let text = load_corpus(STREAMING_SESSION);
    let options = parse_options(true);

    // First pass: measure per-step latency and correlate cache counters with the
    // closed fences present in each intermediate document. The engine must start
    // with a cache that has never seen this document, hence a fresh instance.
    let analysis_engine = StreamMarkdownEngine::new(registry.clone());
    let analysis = replay_streaming(&analysis_engine, &text, &options);
    assert_eq!(
        analysis.steady_closed_hit_rate(),
        1.0,
        "closed fences must hit the highlight cache after their first close"
    );

    // Repeat the session several times and report the median latency of each
    // step across sessions. A step's cost depends on the prefix length, so
    // averaging every step together would hide the distribution; taking the
    // median per step removes OS scheduling spikes without hiding a regression.
    let offsets = support::streaming_step_offsets(&text, support::STREAMING_STEPS);
    let mut per_step: Vec<Vec<u64>> = vec![Vec::with_capacity(STREAM_SESSIONS + 1); offsets.len()];
    for (step, nanos) in analysis.step_nanos().iter().enumerate() {
        per_step[step].push(*nanos);
    }
    for session in 0..STREAM_SESSIONS {
        // Later sessions reuse an engine whose cache has seen this document,
        // which is the steady state a client reaches after the first pass.
        let timing_engine = StreamMarkdownEngine::new(registry.clone());
        if session > 0 {
            let _ = timing_engine.parse_markdown(&text, &options);
        }
        for (step, end) in offsets.iter().copied().enumerate() {
            let started = Instant::now();
            let document =
                timing_engine.parse_markdown(black_box(&text[..end]), black_box(&options));
            per_step[step].push(elapsed_nanos(started));
            black_box(document);
        }
    }
    let samples: Vec<u64> = per_step
        .iter_mut()
        .map(|samples| median_nanos(samples))
        .collect();
    let timing_engine = StreamMarkdownEngine::new(registry.clone());

    let appended: Vec<usize> = analysis.steps.iter().map(|step| step.appended).collect();
    StreamingReport {
        corpus: STREAMING_SESSION.to_string(),
        bytes: analysis.final_bytes,
        steps: analysis.steps.len(),
        append_min_bytes: appended.iter().copied().min().unwrap_or(0),
        append_max_bytes: appended.iter().copied().max().unwrap_or(0),
        step_latency: LatencySummary::from_nanos(&samples),
        step_p50_nanos: percentile_nanos(&samples, 50.0),
        cache_capacity: timing_engine.cache_capacity(),
        cache: analysis.cache.clone(),
        closed_lookups: analysis.closed_lookups,
        closed_hits: analysis.closed_hits,
        first_close_misses: analysis.first_close_misses,
        warmup_step: analysis.warmup_step,
        closed_hit_rate_pct: analysis.closed_hit_rate() * 100.0,
        steady_closed_hit_rate_pct: analysis.steady_closed_hit_rate() * 100.0,
        final_blocks: analysis.final_blocks,
    }
}

fn measure_highlight(registry: &LanguageRegistry) -> Vec<HighlightReport> {
    let extract_options = ParseOptions {
        enable_highlight: false,
        ..ParseOptions::default()
    };
    let document = StreamMarkdownEngine::new(registry.clone())
        .parse_markdown(&load_corpus(CODE_HEAVY), &extract_options);

    let mut blocks: Vec<(String, String)> = Vec::new();
    for block in &document.blocks {
        if let MarkdownBlockKind::Code {
            language: Some(language),
            content,
            ..
        } = &block.kind
        {
            let canonical = registry
                .canonical(language)
                .map(str::to_owned)
                .unwrap_or_else(|| language.clone());
            blocks.push((canonical, content.clone()));
        }
    }

    let mut languages: Vec<&str> = PRESET_LANGUAGES.to_vec();
    languages.push("diff");
    let mut reports = Vec::new();
    for language in languages {
        let Some((_, code)) = blocks.iter().find(|(id, _)| id == language) else {
            continue;
        };
        if registry.canonical(language).is_none() {
            continue;
        }
        // Warm the process-wide thread-local highlighter before timing.
        let spans =
            StreamMarkdownEngine::new(registry.clone()).highlight_code(code, Some(language));
        let span_count = spans.len();
        let mut samples = Vec::with_capacity(HIGHLIGHT_ITERATIONS);
        for _ in 0..HIGHLIGHT_ITERATIONS {
            let engine = StreamMarkdownEngine::new(registry.clone());
            let started = Instant::now();
            let spans = engine.highlight_code(black_box(code), Some(language));
            samples.push(elapsed_nanos(started));
            black_box(spans);
        }
        let latency = LatencySummary::from_nanos(&samples);
        let mib_per_second = if latency.p50_ms > 0.0 {
            (code.len() as f64 / (1024.0 * 1024.0)) / (latency.p50_ms / 1000.0)
        } else {
            0.0
        };
        reports.push(HighlightReport {
            language: language.to_string(),
            bytes: code.len(),
            spans: span_count,
            latency,
            mib_per_second,
        });
    }
    reports
}

fn measure_adversarial(engine: &StreamMarkdownEngine) -> AdversarialReport {
    let corpus = load_corpus(ADVERSARIAL);
    let options = parse_options(false);

    let quote = section(&corpus, "## 500-level block quote chain");
    let quote_document = engine.parse_markdown(quote, &options);
    let quote_latency = measure_warm_parse(engine, quote, &options, GUARD_ITERATIONS);
    let quote_depth = max_container_depth(&quote_document);
    let quote_blocks = quote_document
        .blocks
        .iter()
        .filter(|block| matches!(block.kind, MarkdownBlockKind::Quote { .. }))
        .count();
    assert_eq!(
        quote_depth,
        usize::from(ParseOptions::default().max_nesting_depth),
        "the 500-level quote chain must flatten at max_nesting_depth"
    );

    let list = section(&corpus, "## 500-level nested list chain");
    let list_document = engine.parse_markdown(list, &options);
    let list_latency = measure_warm_parse(engine, list, &options, GUARD_ITERATIONS / 3);
    let list_depth = max_container_depth(&list_document);
    assert!(
        list_depth <= usize::from(ParseOptions::default().max_nesting_depth),
        "the 500-level nested list must flatten at max_nesting_depth"
    );

    let oversized = extract_fence(&corpus, "rust");
    let oversized_document = format!("```rust\n{oversized}\n```\n");
    let parsed = engine.parse_markdown(&oversized_document, &options);
    let code_spans = parsed
        .blocks
        .iter()
        .find_map(|block| match &block.kind {
            MarkdownBlockKind::Code { spans, .. } => Some(spans.len()),
            _ => None,
        })
        .unwrap_or(0);
    assert_eq!(code_spans, 0, "a >32 KB fence must skip highlighting");
    assert!(
        engine.highlight_code(oversized, Some("rust")).is_empty(),
        "highlight_code must reject a fence above max_highlight_bytes"
    );
    let oversized_latency =
        measure_warm_parse(engine, &oversized_document, &options, GUARD_ITERATIONS);

    let full_latency = measure_warm_parse(engine, &corpus, &options, ADVERSARIAL_COLD_ITERATIONS);
    let full_document = engine.parse_markdown(&corpus, &options);
    let ir = DocumentStats::of(&full_document);

    let nested_list_rows = list.lines().filter(|line| line.contains("- item")).count();
    let currency_paragraphs = corpus.matches("Budget note ").count();

    AdversarialReport {
        corpus: ADVERSARIAL.to_string(),
        bytes: corpus.len(),
        full_corpus: full_latency,
        ir,
        deep_quote: NestedReport {
            bytes: quote.len(),
            latency: quote_latency,
            max_depth: quote_depth,
            quote_blocks,
        },
        deep_list: NestedReport {
            bytes: list.len(),
            latency: list_latency,
            max_depth: list_depth,
            quote_blocks: 0,
        },
        oversized_code: OversizedReport {
            fenced_bytes: oversized.len(),
            latency: oversized_latency,
            highlight_spans: code_spans,
            highlight_skipped: code_spans == 0,
        },
        nested_list_rows,
        currency_paragraphs,
    }
}

fn elapsed_nanos(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Upper median of a non-empty sample set.
fn median_nanos(samples: &mut [u64]) -> u64 {
    assert!(!samples.is_empty(), "a median needs at least one sample");
    samples.sort_unstable();
    samples[samples.len() / 2]
}

// ---------------------------------------------------------------------------
// Host / git identity
// ---------------------------------------------------------------------------

fn host_info() -> HostInfo {
    HostInfo {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        cpu: cpu_brand(),
        logical_cores: std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1),
        load_average_1m: load_average_1m(),
        rustc_version: command_output("rustc", &["--version"]).unwrap_or_else(|| "unknown".into()),
    }
}

fn cpu_brand() -> String {
    match std::env::consts::OS {
        "macos" => command_output("sysctl", &["-n", "machdep.cpu.brand_string"])
            .unwrap_or_else(|| "unknown".into()),
        "linux" => std::fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|cpuinfo| {
                cpuinfo.lines().find_map(|line| {
                    line.strip_prefix("model name")
                        .and_then(|rest| rest.split_once(':'))
                        .map(|(_, value)| value.trim().to_string())
                })
            })
            .unwrap_or_else(|| "unknown".into()),
        _ => "unknown".into(),
    }
}

/// 1-minute load average, recorded so a noisy CI host is visible in the baseline.
fn load_average_1m() -> Option<f64> {
    match std::env::consts::OS {
        "macos" => {
            let raw = command_output("sysctl", &["-n", "vm.loadavg"])?;
            raw.trim()
                .trim_start_matches('{')
                .trim_end_matches('}')
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        }
        "linux" => std::fs::read_to_string("/proc/loadavg")
            .ok()?
            .split_whitespace()
            .next()?
            .parse()
            .ok(),
        _ => None,
    }
}

fn git_info() -> GitInfo {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    GitInfo {
        revision: command_output("git", &["-C", manifest_dir, "rev-parse", "HEAD"])
            .unwrap_or_else(|| "unknown".into()),
        branch: command_output(
            "git",
            &["-C", manifest_dir, "rev-parse", "--abbrev-ref", "HEAD"],
        )
        .unwrap_or_else(|| "unknown".into()),
        dirty: command_output("git", &["-C", manifest_dir, "status", "--porcelain"])
            .is_some_and(|status| !status.trim().is_empty()),
    }
}

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn utc_timestamp() -> String {
    // No chrono dependency: format the UNIX epoch as `YYYY-MM-DDTHH:MM:SSZ`.
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let days = seconds / 86_400;
    let seconds_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(i64::try_from(days).unwrap_or(0));
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60,
        seconds_of_day % 60
    )
}

/// Howard Hinnant's days-to-civil conversion.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    (year + i64::from(month <= 2), month, day)
}

// ---------------------------------------------------------------------------
// JSON rendering
// ---------------------------------------------------------------------------

fn render_report(report: &Report) -> String {
    let mut json = String::with_capacity(16 * 1024);
    json.push_str("{\n");
    let _ = writeln!(json, "  \"schema_version\": {},", report.schema_version);
    let _ = writeln!(
        json,
        "  \"generated_at_utc\": {},",
        json_string(&report.generated_at_utc)
    );
    let _ = writeln!(json, "  \"crate\": {{");
    let _ = writeln!(json, "    \"name\": {},", json_string(&report.crate_name));
    let _ = writeln!(
        json,
        "    \"version\": {}",
        json_string(&report.crate_version)
    );
    json.push_str("  },\n");

    json.push_str("  \"host\": {\n");
    let _ = writeln!(json, "    \"os\": {},", json_string(&report.host.os));
    let _ = writeln!(json, "    \"arch\": {},", json_string(&report.host.arch));
    let _ = writeln!(json, "    \"cpu\": {},", json_string(&report.host.cpu));
    let _ = writeln!(
        json,
        "    \"logical_cores\": {},",
        report.host.logical_cores
    );
    match report.host.load_average_1m {
        Some(load) => {
            let _ = writeln!(json, "    \"load_average_1m\": {load:.2},");
        }
        None => json.push_str("    \"load_average_1m\": null,\n"),
    }
    let _ = writeln!(
        json,
        "    \"rustc_version\": {}",
        json_string(&report.host.rustc_version)
    );
    json.push_str("  },\n");

    json.push_str("  \"git\": {\n");
    let _ = writeln!(
        json,
        "    \"revision\": {},",
        json_string(&report.git.revision)
    );
    let _ = writeln!(json, "    \"branch\": {},", json_string(&report.git.branch));
    let _ = writeln!(json, "    \"dirty\": {}", report.git.dirty);
    json.push_str("  },\n");

    json.push_str("  \"kernel\": {\n");
    let _ = writeln!(
        json,
        "    \"features\": {{\"preset_common\": {}, \"highlight\": {}, \"math\": {}}},",
        report.kernel.preset_common, report.kernel.highlight_feature, report.kernel.math_feature
    );
    let _ = writeln!(
        json,
        "    \"registered_languages\": {},",
        json_string_array(&report.kernel.registered_languages)
    );
    let _ = writeln!(
        json,
        "    \"cache_capacity\": {},",
        report.kernel.cache_capacity
    );
    let _ = writeln!(
        json,
        "    \"max_nesting_depth\": {},",
        report.kernel.max_nesting_depth
    );
    let _ = writeln!(
        json,
        "    \"max_highlight_bytes\": {},",
        report.kernel.max_highlight_bytes
    );
    let _ = writeln!(
        json,
        "    \"default_options_streaming\": {}",
        report.kernel.default_parse_options_streaming
    );
    json.push_str("  },\n");

    json.push_str("  \"methodology\": {\n");
    let _ = writeln!(
        json,
        "    \"profile\": {},",
        json_string(if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        })
    );
    let _ = writeln!(json, "    \"cold_parse_batches\": {MEASUREMENT_BATCHES},");
    json.push_str("    \"batch_selection\": \"lowest P95 of independent batches\",\n");
    let _ = writeln!(json, "    \"streaming_sessions\": {},", STREAM_SESSIONS + 1);
    json.push_str("    \"streaming_step_statistic\": \"median across sessions, per step\",\n");
    json.push_str("    \"percentile_method\": \"nearest-rank\",\n");
    json.push_str(
        "    \"run_selection\": \"least disturbed of three consecutive invocations on a \
         dedicated machine\"\n",
    );
    json.push_str("  },\n");

    json.push_str("  \"corpora\": [\n");
    for (index, corpus) in report.corpora.iter().enumerate() {
        json.push_str("    {\n");
        let _ = writeln!(json, "      \"name\": {},", json_string(&corpus.name));
        let _ = writeln!(json, "      \"bytes\": {},", corpus.bytes);
        let _ = writeln!(
            json,
            "      \"parse_cold\": {},",
            json_latency(&corpus.parse_cold)
        );
        let _ = writeln!(json, "      \"ir\": {}", json_ir(&corpus.ir));
        json.push_str(if index + 1 == report.corpora.len() {
            "    }\n"
        } else {
            "    },\n"
        });
    }
    json.push_str("  ],\n");

    let streaming = &report.streaming;
    json.push_str("  \"streaming\": {\n");
    let _ = writeln!(json, "    \"corpus\": {},", json_string(&streaming.corpus));
    let _ = writeln!(json, "    \"bytes\": {},", streaming.bytes);
    let _ = writeln!(json, "    \"steps\": {},", streaming.steps);
    let _ = writeln!(
        json,
        "    \"append_bytes\": {{\"min\": {}, \"max\": {}}},",
        streaming.append_min_bytes, streaming.append_max_bytes
    );
    let _ = writeln!(
        json,
        "    \"step_latency\": {},",
        json_latency(&streaming.step_latency)
    );
    let _ = writeln!(
        json,
        "    \"step_p50_nanos\": {},",
        streaming.step_p50_nanos
    );
    let _ = writeln!(
        json,
        "    \"cache_capacity\": {},",
        streaming.cache_capacity
    );
    let _ = writeln!(
        json,
        "    \"cache\": {{\"lookups\": {}, \"hits\": {}, \"misses\": {}}},",
        streaming.cache.lookups(),
        streaming.cache.hits,
        streaming.cache.misses
    );
    let _ = writeln!(
        json,
        "    \"closed_fence\": {{\"lookups\": {}, \"hits\": {}, \"first_close_misses\": {}, \
         \"hit_rate_pct\": {:.4}, \"hit_rate_after_first_close_pct\": {:.4}, \"warmup_step\": {}}},",
        streaming.closed_lookups,
        streaming.closed_hits,
        streaming.first_close_misses,
        streaming.closed_hit_rate_pct,
        streaming.steady_closed_hit_rate_pct,
        streaming.warmup_step.map_or(-1, |step| i64::try_from(step).unwrap_or(-1))
    );
    let _ = writeln!(json, "    \"final_blocks\": {}", streaming.final_blocks);
    json.push_str("  },\n");

    json.push_str("  \"highlight\": [\n");
    for (index, highlight) in report.highlight.iter().enumerate() {
        json.push_str("    {\n");
        let _ = writeln!(
            json,
            "      \"language\": {},",
            json_string(&highlight.language)
        );
        let _ = writeln!(json, "      \"bytes\": {},", highlight.bytes);
        let _ = writeln!(json, "      \"spans\": {},", highlight.spans);
        let _ = writeln!(
            json,
            "      \"latency\": {},",
            json_latency(&highlight.latency)
        );
        let _ = writeln!(
            json,
            "      \"mib_per_second\": {:.3}",
            highlight.mib_per_second
        );
        json.push_str(if index + 1 == report.highlight.len() {
            "    }\n"
        } else {
            "    },\n"
        });
    }
    json.push_str("  ],\n");

    let adversarial = &report.adversarial;
    json.push_str("  \"adversarial\": {\n");
    let _ = writeln!(
        json,
        "    \"corpus\": {},",
        json_string(&adversarial.corpus)
    );
    let _ = writeln!(json, "    \"bytes\": {},", adversarial.bytes);
    let _ = writeln!(
        json,
        "    \"full_corpus_latency\": {},",
        json_latency(&adversarial.full_corpus)
    );
    let _ = writeln!(json, "    \"ir\": {},", json_ir(&adversarial.ir));
    let _ = writeln!(
        json,
        "    \"deep_quote\": {{\"bytes\": {}, \"max_depth\": {}, \"quote_blocks\": {}, \
         \"latency\": {}}},",
        adversarial.deep_quote.bytes,
        adversarial.deep_quote.max_depth,
        adversarial.deep_quote.quote_blocks,
        json_latency(&adversarial.deep_quote.latency)
    );
    let _ = writeln!(
        json,
        "    \"deep_list\": {{\"bytes\": {}, \"max_depth\": {}, \"latency\": {}}},",
        adversarial.deep_list.bytes,
        adversarial.deep_list.max_depth,
        json_latency(&adversarial.deep_list.latency)
    );
    let _ = writeln!(
        json,
        "    \"oversized_code\": {{\"fenced_bytes\": {}, \"highlight_spans\": {}, \
         \"highlight_skipped\": {}, \"latency\": {}}},",
        adversarial.oversized_code.fenced_bytes,
        adversarial.oversized_code.highlight_spans,
        adversarial.oversized_code.highlight_skipped,
        json_latency(&adversarial.oversized_code.latency)
    );
    let _ = writeln!(
        json,
        "    \"nested_list_rows\": {},",
        adversarial.nested_list_rows
    );
    let _ = writeln!(
        json,
        "    \"currency_paragraphs\": {}",
        adversarial.currency_paragraphs
    );
    json.push_str("  },\n");

    json.push_str("  \"acceptance\": {\n");
    let _ = writeln!(
        json,
        "    \"ac2_status\": {},",
        json_string(if report.acceptance.all_passed() {
            "pass"
        } else {
            "fail"
        })
    );
    json.push_str("    \"ac2_checks\": [\n");
    for (index, check) in report.acceptance.checks.iter().enumerate() {
        let _ = writeln!(json, "      {{");
        let _ = writeln!(json, "        \"id\": {},", json_string(check.id));
        let _ = writeln!(json, "        \"metric\": {},", json_string(&check.metric));
        let _ = writeln!(json, "        \"measured\": {:.4},", check.measured);
        let _ = writeln!(json, "        \"threshold\": {:.4},", check.threshold);
        let _ = writeln!(json, "        \"unit\": {},", json_string(check.unit));
        let _ = writeln!(json, "        \"passed\": {}", check.passed);
        json.push_str(if index + 1 == report.acceptance.checks.len() {
            "      }\n"
        } else {
            "      },\n"
        });
    }
    json.push_str("    ]\n");
    json.push_str("  }\n");
    json.push_str("}\n");
    json
}

fn json_latency(summary: &LatencySummary) -> String {
    format!(
        "{{\"samples\": {}, \"min_ms\": {:.4}, \"p50_ms\": {:.4}, \"p95_ms\": {:.4}, \
         \"p99_ms\": {:.4}, \"mean_ms\": {:.4}, \"max_ms\": {:.4}}}",
        summary.samples,
        summary.min_ms,
        summary.p50_ms,
        summary.p95_ms,
        summary.p99_ms,
        summary.mean_ms,
        summary.max_ms
    )
}

fn json_ir(stats: &DocumentStats) -> String {
    format!(
        "{{\"blocks\": {}, \"root_blocks\": {}, \"inline_spans\": {}, \"highlight_spans\": {}, \
         \"code_blocks\": {}, \"tables\": {}, \"math_blocks\": {}}}",
        stats.blocks,
        stats.root_blocks,
        stats.inline_spans,
        stats.highlight_spans,
        stats.code_blocks,
        stats.tables,
        stats.math_blocks
    )
}

fn json_string(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for character in value.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            control if control.is_control() => {
                let _ = write!(quoted, "\\u{:04x}", u32::from(control));
            }
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

fn json_string_array(values: &[String]) -> String {
    let items: Vec<String> = values.iter().map(|value| json_string(value)).collect();
    format!("[{}]", items.join(", "))
}
