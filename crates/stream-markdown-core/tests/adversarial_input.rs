//! Deterministic adversarial-input sweep for the StreamMarkdown kernel.
//!
//! The parser promises it never fails and never panics on arbitrary input.
//! These tests drive a fixed pseudo-random generator over Markdown/HTML/math
//! token soup and repeat pathological delimiter runs, so combinations of
//! details, fences, math, inline code, raw HTML and nesting are exercised
//! without a network or a fuzzer. They are a cheap permanent guard against
//! panics, hangs and arena corruption on hostile model output.

mod common;

use common::{assert_arena_integrity, engine};
use stream_markdown_core::{MarkdownBlockKind, MarkdownDocument, ParseOptions};

fn xorshift(state: &mut u64) -> u64 {
    let mut value = *state;
    value ^= value << 13;
    value ^= value >> 7;
    value ^= value << 17;
    *state = value;
    value
}

const TOKENS: &[&str] = &[
    "<details>",
    "</details>",
    "<details open>",
    "<DETAILS>",
    "<summary>",
    "</summary>",
    "<summary>Label</summary>",
    "<p>",
    "</p>",
    "<pre>",
    "</pre>",
    "<script>",
    "</script>",
    "<style>",
    "</style>",
    "<textarea>",
    "</textarea>",
    "<!--",
    "-->",
    "<![CDATA[",
    "]]>",
    "<?",
    "?>",
    "<!X",
    "<br>",
    "<br/>",
    "<br />",
    "</br>",
    "<div>",
    "</div>",
    "```",
    "````",
    "~~~",
    "```rust\n",
    "```\n",
    "    ",
    "\t",
    "\n",
    "\n\n",
    "\r\n",
    "> ",
    ">",
    "- ",
    "* ",
    "1. ",
    "|",
    "|---|",
    "`",
    "``",
    "````",
    "\\(",
    "\\)",
    "\\[",
    "\\]",
    "$$",
    "$",
    "\\",
    "\\\\",
    "[",
    "]",
    "](",
    ")",
    "![",
    "javascript:",
    "https://",
    "mailto:",
    "*",
    "**",
    "_",
    "__",
    "~~",
    "&",
    "&amp;",
    "#",
    "##",
    "---",
    "***",
    "é",
    "日本語",
    "😀",
    "\u{feff}",
    "\u{200b}",
    "\u{ff3c}",
    "a",
    "b",
    " ",
    "x",
];

fn soup(seed: &mut u64, tokens: usize) -> String {
    let mut text = String::new();
    for _ in 0..tokens {
        let index = (xorshift(seed) as usize) % TOKENS.len();
        text.push_str(TOKENS[index]);
    }
    text
}

fn check_document(text: &str, document: &MarkdownDocument) {
    assert_arena_integrity(document);
    let text_len = text.len();
    for block in &document.blocks {
        match &block.kind {
            MarkdownBlockKind::Code { content, .. } => {
                assert!(
                    content.len() <= text_len + 16,
                    "code content longer than the input plus fences"
                );
            }
            MarkdownBlockKind::MathBlock { latex, .. } => {
                assert!(latex.len() <= text_len + 16);
            }
            MarkdownBlockKind::Details { summary, .. } => {
                let _ = summary.len();
            }
            MarkdownBlockKind::Table { headers, rows, .. } => {
                for cell in headers {
                    let _ = cell.len();
                }
                for row in rows {
                    for cell in row {
                        let _ = cell.len();
                    }
                }
            }
            _ => {}
        }
    }
}

#[test]
fn adversarial_token_soup_never_panics_and_stays_integrity_clean() {
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let options_list = [
        ParseOptions::default(),
        ParseOptions {
            streaming: true,
            ..ParseOptions::default()
        },
        ParseOptions {
            max_nesting_depth: 0,
            ..ParseOptions::default()
        },
        ParseOptions {
            max_nesting_depth: 1,
            enable_details: false,
            ..ParseOptions::default()
        },
    ];
    for case in 0..400 {
        let tokens = 1 + (xorshift(&mut seed) as usize % 60);
        let text = soup(&mut seed, tokens);
        for options in &options_list {
            let first = engine().parse_markdown(&text, options);
            check_document(&text, &first);
            let second = engine().parse_markdown(&text, options);
            assert_eq!(
                format!("{first:?}"),
                format!("{second:?}"),
                "parse is not deterministic for case {case}, input {text:?}"
            );
        }
    }
}

#[test]
fn pathological_repetition_terminates_with_bounded_output() {
    let cases: &[(&str, usize)] = &[
        ("<details>", 400),
        ("<details><summary>s", 300),
        ("</details>", 400),
        ("<summary>", 400),
        ("<pre>", 400),
        ("<!--", 400),
        ("<![CDATA[", 400),
        ("```", 400),
        ("$$", 400),
        ("\\(", 400),
        ("\\[", 400),
        ("[", 2000),
        ("`", 2000),
        ("*", 2000),
        ("> ", 300),
        (">", 2000),
        ("- ", 300),
        ("    code\n", 200),
        ("\n", 2000),
        ("\u{200b}", 2000),
    ];
    for (token, repeat) in cases {
        let text = token.repeat(*repeat);
        for options in [
            ParseOptions::default(),
            ParseOptions {
                streaming: true,
                ..ParseOptions::default()
            },
        ] {
            let document = engine().parse_markdown(&text, &options);
            check_document(&text, &document);
            assert!(
                document.blocks.len() <= text.len() + 8,
                "block count {} exceeded input bytes {} for {token:?}",
                document.blocks.len(),
                text.len()
            );
        }
    }
}

/// A single line of deeply nested list/quote markers must not trigger the
/// quadratic scans the builder used to perform (per-event suffix scan,
/// per-container depth scan, per-marker thematic/setext scan). At 20k markers
/// a pre-fix debug build took ~6.8 s; the linear parser takes a few
/// milliseconds. The bound is deliberately generous so a loaded CI host does
/// not flake while a return to quadratic scanning still fails clearly; the
/// deterministic work-counter guard lives in
/// `parser::tests::deeply_nested_markers_do_linear_work`.
#[test]
fn deeply_nested_markers_parse_without_quadratic_stall() {
    let options = ParseOptions::default();
    for (name, source, expected_blocks) in [
        ("nested-list", "- ".repeat(20_000) + "x", 17usize),
        ("nested-quote", "> ".repeat(20_000) + "x", 17usize),
    ] {
        let started = std::time::Instant::now();
        let document = engine().parse_markdown(&source, &options);
        let elapsed = started.elapsed();
        check_document(&source, &document);
        assert_eq!(document.blocks.len(), expected_blocks, "{name}");
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "{name}: 20k nested markers took {elapsed:?}; expected linear parsing"
        );
    }
    // Flat-list control: linear before and after the fix.
    let flat = "- x\n".repeat(20_000);
    let started = std::time::Instant::now();
    let document = engine().parse_markdown(&flat, &options);
    let elapsed = started.elapsed();
    check_document(&flat, &document);
    assert_eq!(document.blocks.len(), 20_001);
    assert!(
        elapsed < std::time::Duration::from_secs(3),
        "flat-list control took {elapsed:?}"
    );
}

/// Hostile `<details>` structures and long backslash runs used to be
/// quadratic in the pre-pass: nested tags rescanned the open-element stack per
/// tag, a cross-line inline code window re-checked every earlier span per
/// `<details` candidate, and backslash runs re-counted the preceding run in
/// both the LaTeX delimiter rewrite and the raw-single-dollar parity check.
/// On the reference host 8k nested `<details>` tags took ~1.2 s, 32k took
/// ~19 s and 80k was projected at ~2 minutes; 80 KB of backslashes took ~1.1 s.
///
/// The deterministic work-counter guard lives in
/// `parser::tests::hostile_html_and_backslash_prepasses_do_linear_work`; this
/// test is a generous wall-clock anti-stall backstop for the 32k/80k repros.
/// Cases are ordered so a quadratic regression trips the cheapest guard long
/// before the larger cases would make the suite slow.
#[test]
fn html_details_and_backslash_runs_parse_without_quadratic_stall() {
    let cases: Vec<(&str, String, usize, ParseOptions, u64)> = vec![
        (
            "details-open-close-6k",
            "<details>".repeat(6_000) + &"</details>".repeat(6_000),
            9,
            ParseOptions::default(),
            2,
        ),
        (
            "details-open-close-32k",
            "<details>".repeat(32_000) + &"</details>".repeat(32_000),
            9,
            ParseOptions::default(),
            15,
        ),
        (
            "details-open-close-80k",
            "<details>".repeat(80_000) + &"</details>".repeat(80_000),
            9,
            ParseOptions::default(),
            20,
        ),
        (
            "details-div-nested-32k",
            format!("<details>{}</details>", "<div>".repeat(32_000)),
            2,
            ParseOptions::default(),
            5,
        ),
        (
            "details-p-nested-32k",
            format!(
                "<details><p>{}{}",
                "<details>".repeat(32_000),
                "</details>".repeat(32_001)
            ),
            2,
            ParseOptions::default(),
            5,
        ),
        (
            "details-unmatched-close-32k",
            format!(
                "<details><div>{}{}</details>",
                "<div>".repeat(32_000),
                "</span>".repeat(32_000)
            ),
            2,
            ParseOptions::default(),
            5,
        ),
        (
            "details-code-crossline-80k",
            format!("{}`{}\n`", "`a`".repeat(80_000), "<details>".repeat(80_000)),
            1,
            ParseOptions::default(),
            5,
        ),
        (
            // One long paragraph whose every line opens with a literal stray
            // backtick followed by a `<details` candidate. Rebuilding the
            // cross-line inline-code window per line was quadratic (~2 s at
            // this size, ~8 s at 208 KB); the window is now built once per
            // paragraph. The deterministic work-counter guard is
            // `parser::tests::hostile_html_and_backslash_prepasses_do_linear_work`.
            "details-code-crossline-multiline-16k",
            "`a <details>\n".repeat(16_000),
            1,
            ParseOptions::default(),
            2,
        ),
        (
            "backslash-run-80k",
            "\\".repeat(80_000),
            1,
            ParseOptions::default(),
            5,
        ),
        (
            "backslash-run-math-off-80k",
            "\\".repeat(80_000),
            1,
            ParseOptions {
                enable_math: false,
                ..ParseOptions::default()
            },
            5,
        ),
    ];
    for (name, source, expected_blocks, options, guard_secs) in cases {
        let started = std::time::Instant::now();
        let document = engine().parse_markdown(&source, &options);
        let elapsed = started.elapsed();
        check_document(&source, &document);
        assert_eq!(document.blocks.len(), expected_blocks, "{name}");
        assert!(
            elapsed < std::time::Duration::from_secs(guard_secs),
            "{name}: {} bytes took {elapsed:?}; expected linear parsing under {guard_secs}s",
            source.len()
        );
    }
}

/// Repeated unterminated inline HTML tags, autolinks and comments followed by
/// real math used to rescan the rest of the line for every `<...` candidate in
/// the BUG-126 inline-slot protection scan: `"<a title=\"".repeat(32000) +
/// "\\(x\\)"` (320 KB) took ~3.0 s with math enabled vs ~3.9 ms with math off,
/// and each doubling quadrupled the time. The deterministic work guard is
/// `parser::tests::hostile_html_and_backslash_prepasses_do_linear_work`; this
/// is the generous wall-clock backstop at full size.
#[test]
fn unterminated_inline_html_autolinks_and_comments_near_math_parse_linearly() {
    let cases: Vec<(&str, String)> = vec![
        ("tag-double-quote", "<a title=\"".repeat(32_000) + "\\(x\\)"),
        ("tag-bare", "<a ".repeat(32_000) + "\\(x\\)"),
        ("tag-single-quote", "<b x='".repeat(32_000) + "\\(x\\)"),
        ("autolink", "<https://a ".repeat(32_000) + "\\(x\\)"),
        (
            "comment",
            "a ".to_string() + &"<!-- ".repeat(32_000) + "\\(x\\)",
        ),
    ];
    for (name, source) in cases {
        let started = std::time::Instant::now();
        let document = engine().parse_markdown(&source, &ParseOptions::default());
        let elapsed = started.elapsed();
        check_document(&source, &document);
        assert_eq!(
            document.blocks.len(),
            1,
            "{name}: hostile repetition must stay one paragraph"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "{name}: {} bytes took {elapsed:?}; expected near-linear parsing under 2s",
            source.len()
        );
    }
}
