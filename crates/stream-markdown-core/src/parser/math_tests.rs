use super::{
    details_start, fence_closes, fence_opens, inline_code_spans, paragraph_end, preprocess,
    scan_inline_code, span_contains, BlockState,
};
#[cfg(feature = "math")]
use crate::ir::{InlineKind, InlineSpan, InlineStyle};
use crate::options::ParseOptions;
use crate::parser::details;

fn options() -> ParseOptions {
    ParseOptions::default()
}

fn preprocess_text(source: &str) -> String {
    preprocess(source, &options(), 0).text
}

fn unclosed_fence(source: &str) -> bool {
    preprocess(source, &options(), 0).unclosed_fence
}

#[cfg(feature = "math")]
#[test]
fn rewrites_latex_delimiters_outside_code() {
    let text = preprocess_text(r"a \(x+1\) and \[y\] done");
    assert_eq!(text, "a $x+1$ and $$y$$ done");
}

#[test]
fn keeps_latex_delimiters_inside_fenced_code() {
    let source = "```\n\\(x\\)\n\\[y\\]\n```\n";
    assert_eq!(preprocess_text(source), source);
}

#[test]
fn keeps_latex_delimiters_inside_inline_code() {
    let source = "text `\\(x\\)` tail";
    assert_eq!(preprocess_text(source), source);
}

#[test]
fn escaped_backslash_is_not_math() {
    assert_eq!(preprocess_text(r"\\[x\\]"), r"\\[x\\]");
}

#[cfg(feature = "math")]
#[test]
fn escaped_closers_do_not_end_latex_math() {
    assert_eq!(preprocess_text(r"\(x \\) y\)"), r"$x \\) y$");
    assert_eq!(preprocess_text(r"\(x \\)"), r"\(x \\)");
    assert_eq!(preprocess_text(r"\[x \\] y\]"), r"$$x \\] y$$");
    assert_eq!(preprocess_text(r"\[x \\]"), r"\[x \\]");
    // Odd runs close at the final backslash; even runs leave the `)`/`]`
    // literal so the search continues to the real closer.
    assert_eq!(preprocess_text(r"\(x \\\) y\)"), r"$x \\$ y\)");
    assert_eq!(preprocess_text(r"\(x \\\\) y\)"), r"$x \\\\) y$");
    assert_eq!(preprocess_text(r"\[x \\\] y\]"), r"$$x \\$$ y\]");
    // An odd run leaves the final backslash as a real opener: the first
    // two are a TeX line break (or escaped backslash).
    assert_eq!(preprocess_text(r"\\\(x\)"), r"\\$x$");
}

#[test]
fn blank_line_stops_a_latex_pair() {
    let source = "\\[x\n\nmore text";
    assert_eq!(preprocess_text(source), source);
}

#[cfg(feature = "math")]
#[test]
fn streaming_trailing_open_bracket_becomes_open_display_math() {
    let options = ParseOptions {
        streaming: true,
        ..ParseOptions::default()
    };
    let text = preprocess("\\[x", &options, 0).text;
    assert_eq!(text, "$$x");
}

#[test]
fn blank_lines_inside_fences_do_not_stall_the_scanner() {
    // Regression: an empty line inside a fenced block is just its newline;
    // the line scanner must make progress and let the parser copy it.
    for source in [
        "```\na\n\nb\n```\n",
        "~~~\n\n~~~\n",
        "````\n\n\n````\n",
        "```\na\n\n",
        "```\n\n",
    ] {
        assert_eq!(preprocess_text(source), source);
    }
}

#[test]
fn tildes_and_backticks_fence_tracking() {
    assert_eq!(fence_opens("```rust"), Some((b'`', 3)));
    assert_eq!(fence_opens("   ~~~"), Some((b'~', 3)));
    assert_eq!(fence_opens("    ```"), None);
    assert_eq!(fence_opens("``"), None);
    assert_eq!(fence_opens("``` a`b"), None);
    assert!(fence_closes("```", (b'`', 3)));
    assert!(fence_closes("````  ", (b'`', 3)));
    assert!(!fence_closes("``", (b'`', 3)));
    assert!(!fence_closes("``` x", (b'`', 3)));
    assert!(!fence_closes("    ```", (b'`', 3)));
}

#[test]
fn detects_trailing_open_fence() {
    assert!(unclosed_fence("```\nx"));
    assert!(!unclosed_fence("```\nx\n```\n"));
    assert!(!unclosed_fence("plain"));
    assert!(unclosed_fence("~~~\n"));
    assert!(unclosed_fence("> ~~~\n> code"));
    assert!(unclosed_fence("- ~~~\n  code"));
    assert!(unclosed_fence("> ```\n> code"));
    assert!(!unclosed_fence("- ~~~\n  code\n  ~~~\n"));
    // Indented code is not a fence, so it has no open fence state.
    assert!(!unclosed_fence("    code\n"));
}

#[test]
fn details_placeholders_replace_blocks() {
    let source = "<details><summary>S</summary>body</details>\nplain\n";
    let result = preprocess(source, &options(), 0);
    assert_eq!(result.details.len(), 1);
    assert_eq!(result.details[0].summary, "S");
    assert_eq!(result.details[0].body, "body");
    let namespace = result
        .placeholder_namespace
        .as_deref()
        .expect("placeholder namespace");
    assert!(!source.contains(namespace));
    assert!(result
        .text
        .contains(&details::placeholder_language(namespace, 0)));
}

#[test]
fn details_are_disabled_by_option() {
    let options = ParseOptions {
        enable_details: false,
        ..ParseOptions::default()
    };
    let source = "<details><summary>S</summary>body</details>\n";
    let result = preprocess(source, &options, 0);
    assert!(result.details.is_empty());
    assert_eq!(result.text, source);
}

#[test]
fn inline_code_spans_require_a_matching_backtick_run() {
    assert!(inline_code_spans("plain text").is_empty());
    assert_eq!(inline_code_spans("a `b` c"), vec![2..5]);
    assert_eq!(inline_code_spans("``a`b`` c"), vec![0..7]);
    // A longer run never closes a shorter opener; the final single run does.
    assert_eq!(inline_code_spans("`a``b`"), vec![0..6]);
    // An unmatched run is literal text, not a code span.
    assert!(inline_code_spans("a `b").is_empty());
    // A run without a closer is reported so callers can look past the line.
    assert_eq!(scan_inline_code("a `b").1, Some(2));
    assert_eq!(scan_inline_code("a `b`").1, None);
}

#[test]
fn paragraph_end_stops_at_the_next_blank_line() {
    assert_eq!(paragraph_end("one\ntwo\n\nthree\n", 0), 8);
    assert_eq!(paragraph_end("one\ntwo\n", 0), 8);
    assert_eq!(paragraph_end("one\r\ntwo\r\n \r\nthree", 0), 10);
}

#[test]
fn details_start_skips_inline_code_occurrences() {
    // A tag after a closed code span still opens a details block.
    let source = "a `x` <details>";
    assert_eq!(
        details_start(source, source, 0, &BlockState::default(), &mut None),
        Some(6)
    );
    // A tag inside a same-line code span never does.
    let source = "`<details><summary>S</summary>b</details>`";
    assert_eq!(
        details_start(source, source, 0, &BlockState::default(), &mut None),
        None
    );
    // A span may continue on the next line and still cover the tag.
    let source = "`a <details><summary>S</summary>b</details>\nc`\n";
    let line = &source[..source.find('\n').expect("first line")];
    assert_eq!(
        details_start(source, line, 0, &BlockState::default(), &mut None),
        None
    );
    // A tag in a later code span is skipped in favour of a real one.
    let source = "`<details>` and <details><summary>S</summary>b</details>";
    assert_eq!(
        details_start(source, source, 0, &BlockState::default(), &mut None),
        Some(16)
    );
}

/// `find_open_tag_outside_inline_code` resolves span membership by binary
/// search over the sorted, non-overlapping inline-code ranges. Require it
/// to agree with the naive scan at every byte boundary over deterministic
/// backtick/space/prose soups.
#[test]
fn span_contains_matches_linear_scan() {
    let mut state = 0x243f_6a88_85a3_08d3u64;
    for _ in 0..500 {
        let mut text = String::new();
        for _ in 0..24 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            text.push(match state % 4 {
                0 => '`',
                1 => 'a',
                2 => ' ',
                _ => '`',
            });
        }
        let (spans, _) = scan_inline_code(&text);
        for position in 0..=text.len() {
            assert_eq!(
                span_contains(&spans, position),
                spans.iter().any(|span| span.contains(&position)),
                "position {position} in {text:?} with spans {spans:?}"
            );
        }
    }
    assert!(!span_contains(&[], 0));
    let spans = vec![0..2, 3..7, 8..9, 12..20];
    for position in 0..=22 {
        assert_eq!(
            span_contains(&spans, position),
            spans.iter().any(|span| span.contains(&position)),
            "boundary position {position}"
        );
    }
}

#[cfg(feature = "math")]
fn text_span(value: &str) -> InlineSpan {
    InlineSpan {
        kind: InlineKind::Text {
            value: value.to_string(),
        },
        style: InlineStyle::default(),
        link: None,
    }
}

#[cfg(feature = "math")]
fn spans(values: &[&str]) -> Vec<InlineSpan> {
    values.iter().map(|value| text_span(value)).collect()
}

#[cfg(feature = "math")]
#[test]
fn splits_unclosed_display_math_across_text_events() {
    // pulldown emits the two dollars as separate text events.
    let (prefix, latex) =
        super::split_trailing_unclosed_math(&spans(&["$", "$", "x+1"]), &[true, true, false])
            .expect("open math");
    assert!(prefix.is_empty());
    assert_eq!(latex, "x+1");
}

#[cfg(feature = "math")]
#[test]
fn splits_unclosed_math_after_prefix_text() {
    let (prefix, latex) = super::split_trailing_unclosed_math(
        &spans(&["before ", "$", "$", "x"]),
        &[false, true, true, false],
    )
    .expect("open");
    assert_eq!(prefix.len(), 1);
    assert!(matches!(&prefix[0].kind, InlineKind::Text { value } if value == "before "));
    assert_eq!(latex, "x");
}

#[cfg(feature = "math")]
#[test]
fn no_unclosed_math_without_double_dollar() {
    assert!(super::split_trailing_unclosed_math(&spans(&["price $5"]), &[false]).is_none());
    assert!(super::split_trailing_unclosed_math(&[], &[]).is_none());
}

#[cfg(feature = "math")]
#[test]
fn escaped_or_linked_dollars_do_not_open_math() {
    let escaped = spans(&["$", "$x"]);
    assert!(super::split_trailing_unclosed_math(&escaped, &[false, false]).is_none());

    let mut linked = spans(&["$", "$", "y"]);
    for span in &mut linked {
        span.link = Some(crate::ir::InlineLink {
            url: "https://example.com".to_string(),
            allowed: true,
        });
    }
    assert!(super::split_trailing_unclosed_math(&linked, &[true, true, false]).is_none());
}

#[cfg(feature = "math")]
#[test]
fn raw_double_dollar_after_an_escaped_pair_still_opens_math() {
    let spans = spans(&["$", "$ then ", "$", "$", "x"]);
    let (prefix, latex) =
        super::split_trailing_unclosed_math(&spans, &[false, false, true, true, false])
            .expect("raw pair");
    assert_eq!(prefix.len(), 2);
    assert_eq!(latex, "x");
}

#[cfg(feature = "math")]
#[test]
fn latex_reconstruction_covers_every_inline_kind() {
    let spans = vec![
        text_span("$"),
        text_span("$"),
        text_span("a"),
        InlineSpan {
            kind: InlineKind::Code {
                value: "c".to_string(),
            },
            style: InlineStyle::default(),
            link: None,
        },
        InlineSpan {
            kind: InlineKind::Math {
                latex: "m".to_string(),
            },
            style: InlineStyle::default(),
            link: Some(crate::ir::InlineLink {
                url: "u".to_string(),
                allowed: true,
            }),
        },
        InlineSpan {
            kind: InlineKind::Image {
                alt: "alt".to_string(),
                url: "u".to_string(),
            },
            style: InlineStyle::default(),
            link: None,
        },
        InlineSpan {
            kind: InlineKind::FootnoteRef {
                label: "n".to_string(),
            },
            style: InlineStyle::default(),
            link: None,
        },
        InlineSpan {
            kind: InlineKind::SoftBreak,
            style: InlineStyle::default(),
            link: None,
        },
    ];
    let raw = [true, true, false, false, false, false, false, false];
    let (_, latex) = super::split_trailing_unclosed_math(&spans, &raw).expect("open math");
    assert_eq!(latex, "ac$m$alt[^n]");
}

#[cfg(feature = "math")]
#[test]
fn latex_pairs_never_end_inside_inline_code() {
    for source in [
        "a \\( b `\\)` c",
        "a \\[ b `\\]` c",
        "a \\( b `\\)` and `\\(` c",
    ] {
        assert_eq!(
            preprocess_text(source),
            source,
            "inline code must not supply a LaTeX closer: {source:?}"
        );
    }
}

#[cfg(feature = "math")]
#[test]
fn latex_pairs_never_cross_a_fence_or_raw_html_block() {
    for source in [
        "a \\( b\n```\n\\)\n```\n",
        "a \\[ b\n```\n\\]\n```\n",
        "a \\( b\n<div>\n\\)\n</div>\n",
        "a \\[ b\n<div>\n\\]\n</div>\n",
        "> a \\( b\n> ```\n> \\)\n> ```\n",
        "> a \\[ b\n> ```\n> \\]\n> ```\n",
    ] {
        assert_eq!(
            preprocess_text(source),
            source,
            "a closer inside a code/HTML block must not rewrite the opener: {source:?}"
        );
    }
}

#[cfg(feature = "math")]
#[test]
fn repeated_unmatched_latex_openers_scan_linearly() {
    let single_line = "\\(".repeat(20_000);
    let one_paragraph = ("\\(".repeat(100) + "\n").repeat(100);
    for source in [single_line, one_paragraph] {
        super::reset_scan_work();
        let text = preprocess_text(&source);
        let work = super::take_scan_work();
        assert_eq!(text, source);
        assert!(
            work <= source.len() * 8,
            "closer search scanned {work} bytes for {} bytes of input",
            source.len()
        );
    }
}

#[test]
fn empty_latex_delimiters_remain_literal_text() {
    // The inline branch already refuses an empty body; display delimiters
    // must degrade to literal text too instead of emitting an empty `$$$$`
    // math block. Whitespace-only content follows the same rule.
    for source in [r"\[\]", r"\[  \]", "\\[\n \t \\]", r"\(\)", r"\(  \)"] {
        assert_eq!(
            preprocess_text(source),
            source,
            "empty LaTeX delimiter {source:?} must stay literal"
        );
    }
}

/// Unclosed `<details>` candidates must not make the pre-pass scan the
/// remaining source once per candidate (or once per nested open tag).
///
/// The candidate scan is the most expensive branch of the pre-pass: every
/// line-start `<details>` that is not closed tries to find its matching
/// close. A hostile or simply unusual document (many `<details>` openers,
/// no closers) must stay linear in the input size, because the kernel runs
/// synchronously on the host's render path and promises to never fail.
#[test]
fn repeated_unclosed_details_candidates_scan_linearly() {
    let unclosed = [
        "<details>".repeat(2_000),
        "<details>\n".repeat(2_000),
        "<details>\n\n".repeat(500),
    ];
    for source in unclosed {
        super::reset_scan_work();
        let text = preprocess_text(&source);
        let work = super::take_scan_work();
        assert_eq!(text, source, "the pre-pass must copy unclosed details");
        assert!(
            work <= source.len() * 8,
            "details candidate scan walked {work} bytes for {} bytes of input",
            source.len()
        );
    }
    // A stray closer keeps every other candidate unclosed. Each unclosed
    // candidate is bounded by the source after the fix; this case is
    // reported as a residual (a document with closers but no matching
    // opener still retries the tail scan per candidate), so only the
    // absence of a panic/corruption is asserted here.
    let mut source = "<details>\n\n".repeat(500);
    source.push_str("</details>\n");
    let text = preprocess_text(&source);
    assert!(
        text.contains("__smkd_details_"),
        "the candidate immediately before the stray closer is hoisted"
    );
    assert!(text.len() <= source.len() + 64);
}

/// Complete `<details>` blocks must not make the pre-pass rescan the rest
/// of the source once per block.
///
/// The parser is documented as linear because the host re-parses the whole
/// accumulated Markdown on each visible streaming update. Rebuilding the
/// protected ranges and close search from each block's own body made a
/// document with many complete blocks quadratic: measured debug pre-fix
/// work was 13,245,951 bytes for 32,800 bytes of input (404x), and 3,200
/// blocks / 131 KB took 7.4 s. A document of indented `</details>` lines
/// (each candidate unclosed under the body-relative scan) was worse:
/// 3,200 blocks / 83 KB took 23.4 s.
#[test]
fn repeated_complete_details_blocks_scan_linearly() {
    let complete = "<details><summary>s</summary>x</details>\n".repeat(800);
    let indented_close = "<details>\n    </details>\n\n".repeat(800);
    for source in [complete, indented_close] {
        super::reset_scan_work();
        let text = preprocess_text(&source);
        let work = super::take_scan_work();
        assert!(
            text.contains("__smkd_details_"),
            "complete details blocks must hoist"
        );
        assert!(
            work <= source.len() * 8,
            "details extraction walked {work} bytes for {} bytes of input",
            source.len()
        );
    }
}

/// The O(1) suffix-range check used for each container marker must accept
/// exactly the same suffixes as the full-line predicates it replaced.
#[test]
fn line_suffix_ranges_match_full_scans() {
    use super::{is_setext_underline, is_thematic_break, LineSuffixes};

    fn check(line: &str) {
        let suffixes = LineSuffixes::new(line);
        for start in 0..=line.len() {
            let after = &line[start..];
            assert_eq!(
                suffixes.thematic_break_at(start),
                is_thematic_break(after),
                "thematic break predicate at {start} in {line:?}"
            );
            assert_eq!(
                suffixes.setext_underline_at(start),
                is_setext_underline(after),
                "setext underline predicate at {start} in {line:?}"
            );
        }
    }

    for line in [
        "", " ", "\t", "\r", "---", " - - -", "-*---", "---=", "= = =", "\t- - -", "> > >",
        "- - - - ", "= = x", "----", "_ _ _", "***", "---\r", "= = = ", "x- - -", "- - -x",
        "* * * *", "_-_", "===",
    ] {
        check(line);
    }
    // Every string over the marker/whitespace/foreign alphabet up to five
    // bytes; this covers every boundary the range computation relies on.
    let alphabet = b"-*_= \t\rx+>.";
    let mut current: Vec<Vec<u8>> = vec![Vec::new()];
    for _ in 0..5 {
        let mut next = Vec::new();
        for prefix in &current {
            for &byte in alphabet {
                let mut line = prefix.clone();
                line.push(byte);
                check(std::str::from_utf8(&line).expect("ASCII alphabet"));
                next.push(line);
            }
        }
        current = next;
    }
}

#[cfg(feature = "math")]
#[test]
fn multiline_inline_code_and_latex_update_line_start_for_inline_protection() {
    let engine = crate::StreamMarkdownEngine::new(crate::LanguageRegistry::new());
    let source = "Compare <a title=\"foo `code\nend` \\(x\\)";
    let doc = engine.parse_markdown(source, &ParseOptions::default());
    let has_math_x = doc.blocks.iter().any(|block| match &block.kind {
        crate::MarkdownBlockKind::Paragraph { inlines } => inlines
            .iter()
            .any(|span| matches!(&span.kind, InlineKind::Math { latex } if latex == "x")),
        _ => false,
    });
    assert!(
        has_math_x,
        "expected InlineKind::Math {{ latex: \"x\" }} on line 2 for {source:?}, got {doc:?}"
    );

    let multiline_latex = "\\(a\nb\\) \\(x\\)";
    let doc2 = engine.parse_markdown(multiline_latex, &ParseOptions::default());
    let math_items: Vec<&str> = doc2
        .blocks
        .iter()
        .flat_map(|block| match &block.kind {
            crate::MarkdownBlockKind::Paragraph { inlines } => inlines.as_slice(),
            _ => &[],
        })
        .filter_map(|span| match &span.kind {
            InlineKind::Math { latex } => Some(latex.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(math_items, vec!["a\nb", "x"]);

    // Multi-line LaTeX ending on line 2 followed by an inline code span on the
    // same line must keep `line_start` on line 2 so `inline_code_limit` works.
    let multiline_then_code = "\\(a\nb\\) `code` \\(y\\)";
    let doc3 = engine.parse_markdown(multiline_then_code, &ParseOptions::default());
    let has_math_y = doc3.blocks.iter().any(|block| match &block.kind {
        crate::MarkdownBlockKind::Paragraph { inlines } => inlines
            .iter()
            .any(|span| matches!(&span.kind, InlineKind::Math { latex } if latex == "y")),
        _ => false,
    });
    assert!(
        has_math_y,
        "expected InlineKind::Math {{ latex: \"y\" }} after multiline latex + inline code"
    );
}
