//! Math golden tests: `$(...)$`, `$$...$$`, `\(...\)`, `\[...\]`, currency
//! guards and streaming `is_closed` semantics.
#![cfg(feature = "math")]

mod common;

use common::*;
use stream_markdown_core::{InlineKind, MarkdownBlockKind, ParseOptions};

fn math_block(latex: &str, is_closed: bool) -> MarkdownBlockKind {
    MarkdownBlockKind::MathBlock {
        latex: latex.to_string(),
        is_closed,
    }
}

#[test]
fn parses_dollar_display_and_inline_math() {
    let document = parse("$$x^2$$\n\ninline $a+b$ here\n");
    assert_arena_integrity(&document);
    assert_eq!(document.blocks[0].kind, math_block("x^2", true));
    assert_eq!(text(inlines(&document.blocks[1])), "inline a+b here");
    let math = inlines(&document.blocks[1])
        .iter()
        .find(|span| matches!(span.kind, InlineKind::Math { .. }))
        .expect("inline math");
    assert!(matches!(&math.kind, InlineKind::Math { latex } if latex == "a+b"));
}

#[test]
fn parses_multiline_display_math() {
    let document = parse("$$\na+b\n$$\n");
    assert_arena_integrity(&document);
    let MarkdownBlockKind::MathBlock { latex, is_closed } = &document.blocks[0].kind else {
        panic!("expected math block, got {:?}", document.blocks[0].kind);
    };
    assert_eq!(latex.trim(), "a+b");
    assert!(is_closed);
}

#[test]
fn parses_latex_style_delimiters() {
    let document = parse("\\[y^2\\]\n\ninline \\(z+1\\) math\n");
    assert_arena_integrity(&document);
    assert_eq!(document.blocks[0].kind, math_block("y^2", true));
    let math = inlines(&document.blocks[1])
        .iter()
        .find(|span| matches!(span.kind, InlineKind::Math { .. }))
        .expect("inline math");
    assert!(matches!(&math.kind, InlineKind::Math { latex } if latex == "z+1"));
}

#[test]
fn late_style_multiline_block_math() {
    let document = parse("\\[\nx+1\n\\]\n");
    assert_arena_integrity(&document);
    let MarkdownBlockKind::MathBlock { latex, is_closed } = &document.blocks[0].kind else {
        panic!("expected math block, got {:?}", document.blocks[0].kind);
    };
    assert_eq!(latex.trim(), "x+1");
    assert!(is_closed);
}

#[test]
fn currency_symbols_never_become_math() {
    let cases = [
        "price $5",
        "$100",
        "$50 - $80",
        "costs $100 and $200",
        "price $5 and $6",
    ];
    for source in cases {
        let document = parse(source);
        assert_arena_integrity(&document);
        assert!(
            !document
                .blocks
                .iter()
                .any(|block| matches!(block.kind, MarkdownBlockKind::MathBlock { .. })),
            "unexpected math block for {source:?}"
        );
        for block in &document.blocks {
            if let MarkdownBlockKind::Paragraph { inlines } = &block.kind {
                assert!(
                    !inlines
                        .iter()
                        .any(|span| matches!(span.kind, InlineKind::Math { .. })),
                    "unexpected inline math for {source:?}"
                );
            }
        }
    }
}

#[test]
fn code_never_contains_math() {
    let source = "```\n$x$ and $$y$$ and \\(z\\)\n```\n\n`$a$` inline\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    let MarkdownBlockKind::Code { content, .. } = &document.blocks[0].kind else {
        panic!("expected code block");
    };
    assert_eq!(content, "$x$ and $$y$$ and \\(z\\)\n");
    let spans = inlines(&document.blocks[1]);
    assert!(!spans
        .iter()
        .any(|span| matches!(span.kind, InlineKind::Math { .. })));
    assert_eq!(text(spans), "$a$ inline");
}

#[test]
fn math_can_be_disabled() {
    let options = ParseOptions {
        enable_math: false,
        ..ParseOptions::default()
    };
    let document = parse_with("$$x$$\n\n$a$ and \\(b\\)\n", &options);
    assert!(!document
        .blocks
        .iter()
        .any(|block| matches!(block.kind, MarkdownBlockKind::MathBlock { .. })));
    for block in &document.blocks {
        if let MarkdownBlockKind::Paragraph { inlines } = &block.kind {
            assert!(!inlines
                .iter()
                .any(|span| matches!(span.kind, InlineKind::Math { .. })));
        }
    }
}

#[test]
fn display_math_inside_quote_is_a_child_block() {
    let document = parse("> $$x$$\n");
    assert_arena_integrity(&document);
    let MarkdownBlockKind::Quote {
        child_block_ids, ..
    } = &root(&document, 0).kind
    else {
        panic!("expected quote");
    };
    let blocks = children(&document, child_block_ids);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].kind, math_block("x", true));
}

#[test]
fn display_math_splits_surrounding_paragraphs() {
    let document = parse("text $$x^2$$ tail\n");
    assert_arena_integrity(&document);
    assert_eq!(document.root_ids.len(), 3);
    assert_eq!(text(inlines(&document.blocks[0])), "text ");
    assert_eq!(document.blocks[1].kind, math_block("x^2", true));
    assert_eq!(text(inlines(&document.blocks[2])), " tail");
}

#[test]
fn display_math_inside_heading_stays_inline() {
    let document = parse("# $$x^2$$\n");
    assert_arena_integrity(&document);
    let MarkdownBlockKind::Heading { level, inlines } = &document.blocks[0].kind else {
        panic!("expected heading");
    };
    assert_eq!(*level, 1);
    assert!(inlines
        .iter()
        .any(|span| matches!(span.kind, InlineKind::Math { .. })));
}

#[test]
fn display_math_inside_table_cell_stays_inline() {
    let document = parse("| formula |\n| --- |\n| $$x$$ |\n");
    assert_arena_integrity(&document);
    let MarkdownBlockKind::Table { rows, .. } = &document.blocks[0].kind else {
        panic!("expected table");
    };
    assert!(rows[0][0]
        .iter()
        .any(|span| matches!(span.kind, InlineKind::Math { .. })));
}

#[test]
fn streaming_unclosed_display_math_is_not_closed() {
    let document = streaming("$$x^2");
    assert_arena_integrity(&document);
    assert_eq!(document.blocks.len(), 1);
    assert_eq!(document.blocks[0].kind, math_block("x^2", false));
}

#[test]
fn streaming_unclosed_latex_bracket_is_not_closed() {
    let document = streaming("\\[x+1");
    assert_arena_integrity(&document);
    assert_eq!(document.blocks.len(), 1);
    assert_eq!(document.blocks[0].kind, math_block("x+1", false));
}

#[test]
fn streaming_unclosed_math_keeps_prefix_text() {
    let document = streaming("before $$x");
    assert_arena_integrity(&document);
    assert_eq!(document.root_ids.len(), 2);
    assert_eq!(text(inlines(&document.blocks[0])), "before ");
    assert_eq!(document.blocks[1].kind, math_block("x", false));

    let document = streaming("> before $$x");
    assert_arena_integrity(&document);
    let MarkdownBlockKind::Quote {
        child_block_ids, ..
    } = &root(&document, 0).kind
    else {
        panic!("expected quote");
    };
    let blocks = children(&document, child_block_ids);
    assert_eq!(blocks.len(), 2);
    assert_eq!(text(inlines(blocks[0])), "before ");
    assert_eq!(blocks[1].kind, math_block("x", false));
}

#[test]
fn streaming_unclosed_math_does_not_swallow_following_paragraphs() {
    let document = streaming("$$x\n\nafter");
    assert_arena_integrity(&document);
    assert!(!document
        .blocks
        .iter()
        .any(|block| matches!(block.kind, MarkdownBlockKind::MathBlock { .. })));
    assert_eq!(document.root_ids.len(), 2);
    assert_eq!(text(inlines(&document.blocks[0])), "$$x");
    assert_eq!(text(inlines(&document.blocks[1])), "after");
}

#[test]
fn closed_math_in_streaming_mode_is_closed() {
    let document = streaming("$$x$$");
    assert_arena_integrity(&document);
    assert_eq!(document.blocks[0].kind, math_block("x", true));
}

#[test]
fn unclosed_math_only_applies_to_the_last_paragraph() {
    // The final paragraph is a normal one, so the earlier `$$x` stays literal
    // text even in streaming mode.
    let document = streaming("$$x\n\nlast");
    assert!(!document
        .blocks
        .iter()
        .any(|block| matches!(block.kind, MarkdownBlockKind::MathBlock { .. })));
}
