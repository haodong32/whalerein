//! Criterion micro-benchmarks for the StreamMarkdown Rust kernel.
//!
//! Four groups mirror plan section 8.2 layer 1:
//!
//! - `parse_cold`: full parse of every fixed corpus with an empty highlight
//!   cache, including tree-sitter highlighting for its fenced blocks.
//! - `parse_streaming_step`: the 200-step streaming replay of
//!   `streaming_session_8kb.md`, plus the closed-fence cache-hit accounting the
//!   anti-regression rule (section 8.3) requires to stay at 100 %.
//! - `highlight_per_language`: per-language throughput in MB/s for the 17
//!   `preset-common` languages plus `diff`, always with a cold cache.
//! - `adversarial_guard`: flattening depth, the >32 KB highlight skip and the
//!   full adversarial corpus, with IR node/span counts printed for the baseline.
//!
//! Run with the bundled grammars enabled:
//!
//! ```bash
//! cargo bench -p stream-markdown-core --all-features
//! ```
//!
//! `benches/support/mod.rs` also backs `examples/bench_report.rs`, so the corpus
//! bytes and the 200 append boundaries are identical in both entry points.

mod support;

use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, Throughput};
use stream_markdown_core::{MarkdownBlockKind, ParseOptions, StreamMarkdownEngine};

use support::{
    build_engine, corpora, extract_fence, load_corpus, max_container_depth, parse_options,
    replay_streaming, section, DocumentStats, ADVERSARIAL, CODE_HEAVY, PRESET_LANGUAGES,
    STREAMING_SESSION, STREAMING_STEPS,
};

/// `preset-common` is the language set WhaleRein ships; without it the bench
/// still compiles and runs, it just cannot measure tree-sitter throughput.
fn has_preset() -> bool {
    build_engine().registry().canonical("rust").is_some()
}

fn bench_parse_cold(c: &mut Criterion) {
    let registry = build_engine().registry().clone();
    let options = parse_options(false);
    let corpora = corpora();

    let mut group = c.benchmark_group("parse_cold");
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(2));
    for corpus in &corpora {
        group.throughput(Throughput::Bytes(
            u64::try_from(corpus.bytes()).unwrap_or(u64::MAX),
        ));
        group.bench_with_input(
            BenchmarkId::from_parameter(corpus.name),
            &corpus.text,
            |bencher, text| {
                bencher.iter_batched(
                    // A fresh cache per iteration is the only honest way to
                    // call the parse cold: the registry (compiled queries) is
                    // shared, the LRU is empty.
                    || StreamMarkdownEngine::new(registry.clone()),
                    |engine| black_box(engine.parse_markdown(black_box(text), black_box(&options))),
                    BatchSize::SmallInput,
                );
            },
        );
    }
    group.finish();
}

fn bench_parse_streaming_step(c: &mut Criterion) {
    let text = load_corpus(STREAMING_SESSION);
    let options = parse_options(true);
    // The replay analyses cache behaviour and therefore needs an engine whose
    // cache has never seen this document (see `replay_streaming`'s contract).
    let analysis_engine = build_engine();
    let analysis = replay_streaming(&analysis_engine, &text, &options);
    assert_eq!(analysis.steps.len(), STREAMING_STEPS);
    assert_eq!(
        analysis.steady_closed_hit_rate(),
        1.0,
        "closed fences must hit the highlight cache on every append after they close"
    );
    eprintln!(
        "parse_streaming_step: {} steps, {} bytes, closed-fence hit rate {:.1}% after first close \
         ({} first-close misses, {} lookups)",
        analysis.steps.len(),
        analysis.final_bytes,
        analysis.steady_closed_hit_rate() * 100.0,
        analysis.first_close_misses,
        analysis.closed_lookups,
    );

    let mut group = c.benchmark_group("parse_streaming_step");
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(2));
    group.throughput(Throughput::Elements(
        u64::try_from(STREAMING_STEPS).unwrap_or(u64::MAX),
    ));
    group.bench_function("streaming_200_steps", |bencher| {
        // A fresh engine per iteration keeps the replay honest: every session
        // starts from an empty highlight cache, so the growing tail fence has to
        // be re-highlighted on each append exactly like a real streaming reply.
        // The engine construction is setup and excluded from the measurement.
        bencher.iter_batched(
            build_engine,
            |engine| {
                for end in support::streaming_step_offsets(&text, STREAMING_STEPS) {
                    black_box(engine.parse_markdown(black_box(&text[..end]), black_box(&options)));
                }
            },
            BatchSize::PerIteration,
        );
    });
    group.finish();
}

fn bench_highlight_per_language(c: &mut Criterion) {
    let registry = build_engine().registry().clone();
    let extract_options = ParseOptions {
        enable_highlight: false,
        ..ParseOptions::default()
    };
    let document = build_engine().parse_markdown(&load_corpus(CODE_HEAVY), &extract_options);

    // Map every fenced block in the code-heavy corpus to its canonical language.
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

    let mut group = c.benchmark_group("highlight_per_language");
    group.warm_up_time(Duration::from_millis(300));
    group.measurement_time(Duration::from_secs(1));
    group.sample_size(20);

    let mut languages: Vec<&str> = PRESET_LANGUAGES.to_vec();
    languages.push("diff");
    for language in languages {
        let Some((_, code)) = blocks.iter().find(|(id, _)| id == language) else {
            eprintln!("highlight_per_language: no {language} block in {CODE_HEAVY}, skipping");
            continue;
        };
        if registry.canonical(language).is_none() {
            eprintln!(
                "highlight_per_language: {language} grammar not enabled in this build, skipping"
            );
            continue;
        }
        if language != "diff" {
            let spans = build_engine().highlight_code(code, Some(language));
            assert!(
                !spans.is_empty(),
                "the {language} fixture block must produce highlight spans"
            );
        }
        group.throughput(Throughput::Bytes(
            u64::try_from(code.len()).unwrap_or(u64::MAX),
        ));
        group.bench_with_input(
            BenchmarkId::from_parameter(language),
            code,
            |bencher, code| {
                bencher.iter_batched(
                    || StreamMarkdownEngine::new(registry.clone()),
                    |engine| black_box(engine.highlight_code(black_box(code), Some(language))),
                    BatchSize::SmallInput,
                );
            },
        );
    }
    group.finish();
}

fn bench_adversarial_guard(c: &mut Criterion) {
    let engine = build_engine();
    let options = parse_options(false);
    let corpus = load_corpus(ADVERSARIAL);

    // --- 500-level nesting must flatten at the cap and never recurse. --------
    let quote = section(&corpus, "## 500-level block quote chain");
    let quote_document = engine.parse_markdown(quote, &options);
    let quote_quotes = quote_document
        .blocks
        .iter()
        .filter(|block| matches!(block.kind, MarkdownBlockKind::Quote { .. }))
        .count();
    assert_eq!(
        quote_quotes,
        usize::from(ParseOptions::default().max_nesting_depth),
        "a 500-level quote chain must flatten to the configured nesting cap"
    );
    assert_eq!(
        max_container_depth(&quote_document),
        usize::from(ParseOptions::default().max_nesting_depth),
        "the flattened arena must not nest deeper than the cap"
    );

    let list = section(&corpus, "## 500-level nested list chain");
    let list_document = engine.parse_markdown(list, &options);
    assert!(
        !list_document.blocks.is_empty(),
        "nested list must produce blocks"
    );
    assert!(
        max_container_depth(&list_document)
            <= usize::from(ParseOptions::default().max_nesting_depth),
        "a 500-level list chain must flatten at the nesting cap"
    );

    // --- A >32 KB fence is parsed but never highlighted. --------------------
    let oversized = extract_fence(&corpus, "rust");
    assert!(
        oversized.len() > usize::try_from(ParseOptions::default().max_highlight_bytes).unwrap_or(0),
        "the adversarial fence must exceed the 32 KB highlight cap"
    );
    let oversized_document =
        engine.parse_markdown(&format!("```rust\n{oversized}\n```\n"), &options);
    let oversized_block = oversized_document
        .blocks
        .iter()
        .find_map(|block| match &block.kind {
            MarkdownBlockKind::Code {
                content,
                spans,
                is_closed,
                ..
            } => Some((content, spans, is_closed)),
            _ => None,
        })
        .expect("oversized fence must still become a Code block");
    assert!(oversized_block.2, "a closed fence is closed");
    assert!(
        oversized_block.1.is_empty(),
        "a fence above max_highlight_bytes must skip highlighting"
    );
    assert!(
        engine.highlight_code(oversized, Some("rust")).is_empty(),
        "highlight_code must reject a fence above max_highlight_bytes"
    );

    // --- IR node/span counts for the full hostile document. ----------------
    let full_document = engine.parse_markdown(&corpus, &options);
    let stats = DocumentStats::of(&full_document);
    assert!(stats.blocks > 0);
    eprintln!(
        "adversarial_guard: quote_depth={} list_depth={} oversized_code_bytes={} \
         blocks={} root_blocks={} inline_spans={} highlight_spans={} code_blocks={} tables={} \
         math_blocks={}",
        max_container_depth(&quote_document),
        max_container_depth(&list_document),
        oversized.len(),
        stats.blocks,
        stats.root_blocks,
        stats.inline_spans,
        stats.highlight_spans,
        stats.code_blocks,
        stats.tables,
        stats.math_blocks,
    );

    let mut group = c.benchmark_group("adversarial_guard");
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(2));
    group.throughput(Throughput::Bytes(
        u64::try_from(quote.len()).unwrap_or(u64::MAX),
    ));
    group.bench_function("deep_quote_flatten", |bencher| {
        bencher.iter(|| black_box(engine.parse_markdown(black_box(quote), black_box(&options))));
    });
    group.throughput(Throughput::Bytes(
        u64::try_from(list.len()).unwrap_or(u64::MAX),
    ));
    group.bench_function("deep_list_flatten", |bencher| {
        bencher.iter(|| black_box(engine.parse_markdown(black_box(list), black_box(&options))));
    });
    let oversized_document = format!("```rust\n{oversized}\n```\n");
    group.throughput(Throughput::Bytes(
        u64::try_from(oversized_document.len()).unwrap_or(u64::MAX),
    ));
    group.bench_function("oversized_code_skip", |bencher| {
        bencher.iter(|| {
            black_box(engine.parse_markdown(black_box(&oversized_document), black_box(&options)))
        });
    });
    group.throughput(Throughput::Bytes(
        u64::try_from(corpus.len()).unwrap_or(u64::MAX),
    ));
    group.bench_function("adversarial_full_corpus", |bencher| {
        bencher.iter(|| black_box(engine.parse_markdown(black_box(&corpus), black_box(&options))));
    });
    group.finish();
}

fn benchmarks(c: &mut Criterion) {
    if has_preset() {
        eprintln!("benchmarks: preset-common grammars enabled");
    } else {
        eprintln!(
            "benchmarks: no tree-sitter grammar enabled; run with \
             `--features preset-common` (or `--all-features`) for highlight numbers"
        );
    }
    bench_parse_cold(c);
    bench_parse_streaming_step(c);
    bench_highlight_per_language(c);
    bench_adversarial_guard(c);
}

criterion_group!(benches, benchmarks);
criterion_main!(benches);
