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
fn latex_delimiters_never_pair_with_closers_in_inline_code() {
    let cases = [("a \\( b `\\)` c", "\\)"), ("a \\[ b `\\]` c", "\\]")];
    for (source, expected_code) in cases {
        let document = parse(source);
        assert_arena_integrity(&document);
        assert_eq!(document.root_ids.len(), 1, "one paragraph for {source:?}");
        assert!(
            !document
                .blocks
                .iter()
                .any(|block| matches!(&block.kind, MarkdownBlockKind::MathBlock { .. })),
            "a closer in inline code must not create a math block: {source:?}"
        );
        let spans = inlines(root(&document, 0));
        assert!(
            !spans
                .iter()
                .any(|span| matches!(&span.kind, InlineKind::Math { .. })),
            "a closer in inline code must not create inline math: {source:?}"
        );
        assert!(
            spans.iter().any(
                |span| matches!(&span.kind, InlineKind::Code { value } if value == expected_code)
            ),
            "the inline code span must stay intact for {source:?}"
        );
    }
}

#[test]
fn latex_delimiters_never_pair_across_a_fenced_code_block() {
    for (source, expected_text, expected_code) in [
        ("a \\( b\n```\n\\)\n```\n", "a ( b", "\\)\n"),
        ("a \\[ b\n```\n\\]\n```\n", "a [ b", "\\]\n"),
    ] {
        let document = parse(source);
        assert_arena_integrity(&document);
        assert_eq!(
            document.root_ids.len(),
            2,
            "paragraph + code for {source:?}"
        );
        assert_eq!(text(inlines(root(&document, 0))), expected_text);
        match &root(&document, 1).kind {
            MarkdownBlockKind::Code { content, .. } => {
                assert_eq!(content, expected_code, "fence content for {source:?}");
            }
            other => panic!("expected fenced code for {source:?}, got {other:?}"),
        }
        assert!(
            !document
                .blocks
                .iter()
                .any(|block| matches!(&block.kind, MarkdownBlockKind::MathBlock { .. })),
            "a closer in a fence must not create a math block: {source:?}"
        );
    }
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
fn latex_math_inside_indented_and_nested_code_blocks_is_preserved() {
    #[derive(Clone, Copy)]
    enum Place {
        Root,
        Quote,
        List,
    }

    let cases = [
        ("    \\(x\\)\n", "\\(x\\)\n", Place::Root),
        ("    \\[y\\]\n", "\\[y\\]\n", Place::Root),
        ("Heading\n===\n    \\(x\\)\n", "\\(x\\)\n", Place::Root),
        ("> ~~~\n> \\(x\\)\n> ~~~\n", "\\(x\\)\n", Place::Quote),
        ("- ~~~\n  \\(x\\)\n  ~~~\n", "\\(x\\)\n", Place::List),
        (">   ~~~\n>   \\(x\\)\n>   ~~~\n", "\\(x\\)\n", Place::Quote),
        (
            "- a\n    ~~~\n    \\(x\\)\n    ~~~\n",
            "\\(x\\)\n",
            Place::List,
        ),
        ("> ```\n> \\(x\\)\n> ```\n", "\\(x\\)\n", Place::Quote),
        ("- ```\n  \\(x\\)\n  ```\n", "\\(x\\)\n", Place::List),
    ];
    for (source, expected, place) in cases {
        let document = parse(source);
        assert_arena_integrity(&document);
        let (code_index, code) = document
            .blocks
            .iter()
            .enumerate()
            .find(|(_, block)| matches!(block.kind, MarkdownBlockKind::Code { .. }))
            .map(|(index, block)| (index as u32, block))
            .unwrap_or_else(|| panic!("expected a code block for {source:?}"));
        let MarkdownBlockKind::Code { content, .. } = &code.kind else {
            unreachable!()
        };
        assert_eq!(content, expected, "code content for {source:?}");
        assert!(
            !document
                .blocks
                .iter()
                .any(|block| matches!(block.kind, MarkdownBlockKind::MathBlock { .. })),
            "code block must not produce math for {source:?}"
        );
        match place {
            Place::Root => assert!(
                document.root_ids.contains(&code_index),
                "indented code must stay top level for {source:?}"
            ),
            Place::Quote => {
                let MarkdownBlockKind::Quote {
                    child_block_ids, ..
                } = &root(&document, 0).kind
                else {
                    panic!(
                        "expected quote for {source:?}, got {:?}",
                        root(&document, 0).kind
                    );
                };
                assert!(
                    child_block_ids.contains(&code_index),
                    "code must stay inside its quote for {source:?}"
                );
            }
            Place::List => {
                let MarkdownBlockKind::List { items, .. } = &root(&document, 0).kind else {
                    panic!(
                        "expected list for {source:?}, got {:?}",
                        root(&document, 0).kind
                    );
                };
                assert!(
                    items
                        .iter()
                        .any(|item| item.child_block_ids.contains(&code_index)),
                    "code must stay inside its list item for {source:?}"
                );
            }
        }
    }
}

#[test]
fn tab_indentation_preserves_latex_math_in_code_and_paragraphs() {
    #[derive(Clone, Copy)]
    enum Place {
        Root,
        Quote,
        List,
    }

    let cases = [
        ("\t\\(x\\)\n", "\\(x\\)\n", Place::Root),
        (" \t\\(x\\)\n", "\\(x\\)\n", Place::Root),
        ("  \t\\(x\\)\n", "\\(x\\)\n", Place::Root),
        (">   \t\\(x\\)\n", "  \\(x\\)\n", Place::Quote),
        ("-\t\t\\(x\\)\n", "  \\(x\\)\n", Place::List),
    ];
    for (source, expected, place) in cases {
        let document = parse(source);
        assert_arena_integrity(&document);
        let (code_index, code) = document
            .blocks
            .iter()
            .enumerate()
            .find(|(_, block)| matches!(block.kind, MarkdownBlockKind::Code { .. }))
            .map(|(index, block)| (index as u32, block))
            .unwrap_or_else(|| panic!("expected a code block for {source:?}"));
        let MarkdownBlockKind::Code { content, .. } = &code.kind else {
            unreachable!()
        };
        assert_eq!(content, expected, "code content for {source:?}");
        assert!(
            !document
                .blocks
                .iter()
                .any(|block| matches!(block.kind, MarkdownBlockKind::MathBlock { .. })),
            "tab-indented code must not produce math for {source:?}"
        );
        match place {
            Place::Root => assert!(
                document.root_ids.contains(&code_index),
                "tab-indented code must stay top level for {source:?}"
            ),
            Place::Quote => {
                let MarkdownBlockKind::Quote {
                    child_block_ids, ..
                } = &root(&document, 0).kind
                else {
                    panic!(
                        "expected quote for {source:?}, got {:?}",
                        root(&document, 0).kind
                    );
                };
                assert!(
                    child_block_ids.contains(&code_index),
                    "tab-indented code must stay inside its quote for {source:?}"
                );
            }
            Place::List => {
                let MarkdownBlockKind::List { items, .. } = &root(&document, 0).kind else {
                    panic!(
                        "expected list for {source:?}, got {:?}",
                        root(&document, 0).kind
                    );
                };
                assert!(
                    items
                        .iter()
                        .any(|item| item.child_block_ids.contains(&code_index)),
                    "tab-indented code must stay inside its list item for {source:?}"
                );
            }
        }
    }

    // A tab-indented continuation line does not start code in an open
    // paragraph, so its LaTeX delimiter is still rewritten as math.
    for source in ["text\n\t\\(x\\)\n", "- a\n\t\\(x\\)\n"] {
        let document = parse(source);
        assert_arena_integrity(&document);
        assert!(
            !document
                .blocks
                .iter()
                .any(|block| matches!(block.kind, MarkdownBlockKind::Code { .. })),
            "tab-indented paragraph continuation must not become code for {source:?}"
        );
        assert!(
            document.blocks.iter().any(|block| matches!(
                &block.kind,
                MarkdownBlockKind::Paragraph { inlines }
                    if inlines.iter().any(|span| matches!(
                        &span.kind,
                        InlineKind::Math { latex } if latex == "x"
                    ))
            )),
            "tab-indented paragraph continuation math must be rewritten for {source:?}"
        );
    }
}

#[test]
fn indented_math_that_continues_a_paragraph_is_still_rewritten() {
    for source in ["text\n    \\(x\\)\n", "- item\n      \\(x\\)\n"] {
        let document = parse(source);
        assert_arena_integrity(&document);
        assert!(
            !document
                .blocks
                .iter()
                .any(|block| matches!(block.kind, MarkdownBlockKind::Code { .. })),
            "indented paragraph continuation must not become code for {source:?}"
        );
        assert!(
            document.blocks.iter().any(|block| matches!(
                &block.kind,
                MarkdownBlockKind::Paragraph { inlines }
                    if inlines.iter().any(|span| matches!(
                        &span.kind,
                        InlineKind::Math { latex } if latex == "x"
                    ))
            )),
            "indented paragraph continuation math must be rewritten for {source:?}"
        );
    }
}

#[test]
fn list_nested_fence_does_not_leak_state_into_following_math() {
    let document = parse("- ~~~\n  \\(x\\)\n  ~~~\n\n\\(y\\)\n");
    assert_arena_integrity(&document);
    let MarkdownBlockKind::List { items, .. } = &root(&document, 0).kind else {
        panic!("expected list, got {:?}", root(&document, 0).kind);
    };
    let children_of_item = children(&document, &items[0].child_block_ids);
    let code = children_of_item
        .iter()
        .find(|block| matches!(block.kind, MarkdownBlockKind::Code { .. }))
        .expect("code block inside list item");
    match &code.kind {
        MarkdownBlockKind::Code { content, .. } => assert_eq!(content, "\\(x\\)\n"),
        _ => unreachable!(),
    }

    let paragraph = root(&document, 1);
    assert_eq!(text(inlines(paragraph)), "y");
    assert!(
        inlines(paragraph)
            .iter()
            .any(|span| matches!(&span.kind, InlineKind::Math { latex } if latex == "y")),
        "following \\(y\\) must still become math"
    );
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

#[test]
fn raw_html_blocks_do_not_rewrite_latex_math() {
    // Block tags, standalone tags, comments, processing instructions,
    // declarations, CDATA and script-like raw HTML all pass through verbatim.
    let sources = [
        "<div>\n    \\(x\\)\n</div>",
        "<span>\n    \\(x\\)\n</span>",
        "<span class=\"x\" data-y='z' disabled>\n    \\(x\\)\n</span>",
        "<!--\n    \\(x\\)\n-->",
        "<?\n    \\(x\\)\n?>",
        "<!DOCTYPE\n    \\(x\\)\n>",
        "<![CDATA[\n    \\(x\\)\n]]>",
        "<script>\n\n    \\(x\\)\n</script>",
        "<details>\n    \\(x\\)",
    ];
    for source in sources {
        for (label, document) in [("settled", parse(source)), ("streaming", streaming(source))] {
            assert_arena_integrity(&document);
            assert_eq!(
                document.root_ids.len(),
                1,
                "{label}: root count for {source:?}"
            );
            let block = root(&document, 0);
            assert_eq!(text(inlines(block)), source, "{label}: raw HTML text");
            assert!(
                !document
                    .blocks
                    .iter()
                    .any(|block| matches!(block.kind, MarkdownBlockKind::MathBlock { .. })),
                "{label}: raw HTML must not become math"
            );
            assert!(
                !inlines(block)
                    .iter()
                    .any(|span| matches!(span.kind, InlineKind::Math { .. })),
                "{label}: raw HTML must not contain inline math"
            );
        }
    }

    // The raw HTML block ends at the blank line, so later math still parses.
    let source = "<div>\n    \\(x\\)\n</div>\n\n\\[y\\]\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    assert_eq!(document.root_ids.len(), 2);
    assert_eq!(
        text(inlines(root(&document, 0))),
        "<div>\n    \\(x\\)\n</div>"
    );
    assert_eq!(root(&document, 1).kind, math_block("y", true));

    // Inline HTML in a prose line is not an HTML block, so math outside tags
    // is still rewritten.
    let document = parse("Inline <span>\\(x\\)</span>\n");
    assert_arena_integrity(&document);
    assert!(document.blocks.iter().any(|block| matches!(
        &block.kind,
        MarkdownBlockKind::Paragraph { inlines }
            if inlines
                .iter()
                .any(|span| matches!(&span.kind, InlineKind::Math { latex } if latex == "x"))
    )));
}

#[test]
fn container_nested_details_raw_html_does_not_rewrite_latex_math() {
    // A list-continuation <details> stays raw HTML instead of becoming a
    // Details block, and the raw HTML block it opens keeps following lines
    // verbatim until the blank line, so LaTeX delimiters inside are not math.
    let document = parse("- item\n  <details><summary>S</summary>body</details>\n  \\(x\\)\n");
    assert_arena_integrity(&document);
    assert!(
        !document
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
        "list-continuation <details> must stay literal raw HTML"
    );
    assert!(
        !document.blocks.iter().any(|block| matches!(
            &block.kind,
            MarkdownBlockKind::Paragraph { inlines }
                if inlines
                    .iter()
                    .any(|span| matches!(span.kind, InlineKind::Math { .. }))
        )),
        "raw HTML inside a list item must not contain inline math"
    );
    assert_eq!(document.root_ids.len(), 1);
    let MarkdownBlockKind::List { items, .. } = &root(&document, 0).kind else {
        panic!("expected list, got {:?}", root(&document, 0).kind);
    };
    let blocks = children(&document, &items[0].child_block_ids);
    assert_eq!(blocks.len(), 2);
    assert_eq!(text(inlines(blocks[0])), "item");
    assert_eq!(
        text(inlines(blocks[1])),
        "<details><summary>S</summary>body</details>\n\\(x\\)"
    );

    // The blank line ends the raw HTML block, so later math parses again.
    let document = parse("- item\n  <details><summary>S</summary>body</details>\n\n  \\(x\\)\n");
    assert_arena_integrity(&document);
    let MarkdownBlockKind::List { items, .. } = &root(&document, 0).kind else {
        panic!("expected list, got {:?}", root(&document, 0).kind);
    };
    let blocks = children(&document, &items[0].child_block_ids);
    assert_eq!(blocks.len(), 3);
    assert_eq!(text(inlines(blocks[0])), "item");
    assert_eq!(
        text(inlines(blocks[1])),
        "<details><summary>S</summary>body</details>"
    );
    assert!(
        inlines(blocks[2])
            .iter()
            .any(|span| matches!(&span.kind, InlineKind::Math { latex } if latex == "x")),
        "math after the raw HTML block must parse again"
    );
}

#[test]
fn streaming_escaped_dollars_stay_literal_text() {
    for (source, expected) in [("literal \\$\\$x", "literal $$x"), ("\\$\\$", "$$")] {
        for (label, document) in [("settled", parse(source)), ("streaming", streaming(source))] {
            assert_arena_integrity(&document);
            assert_eq!(
                document.root_ids.len(),
                1,
                "{label}: root count for {source:?}"
            );
            assert!(
                !document
                    .blocks
                    .iter()
                    .any(|block| matches!(block.kind, MarkdownBlockKind::MathBlock { .. })),
                "{label}: escaped dollars must not open math for {source:?}"
            );
            assert_eq!(
                text(inlines(root(&document, 0))),
                expected,
                "{label}: escaped text for {source:?}"
            );
        }
    }
}

#[test]
fn streaming_link_text_is_not_split_into_open_math() {
    let source = "See [x$$y](https://example.com)";
    let document = streaming(source);
    assert_arena_integrity(&document);
    assert_eq!(
        document.root_ids.len(),
        1,
        "link must stay in one paragraph"
    );
    assert!(
        !document
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::MathBlock { .. })),
        "link text must not become math"
    );
    let paragraph = root(&document, 0);
    assert_eq!(text(inlines(paragraph)), "See x$$y");
    assert!(
        inlines(paragraph).iter().any(|span| span
            .link
            .as_ref()
            .is_some_and(|link| link.url == "https://example.com")),
        "link must be preserved"
    );
    assert!(
        !inlines(paragraph)
            .iter()
            .any(|span| matches!(span.kind, InlineKind::Math { .. })),
        "link text must not become inline math"
    );
}

#[test]
fn streaming_unclosed_math_in_tight_list_item_is_not_closed() {
    let cases = [
        ("- $$x", None),
        ("- before $$x", Some("before ")),
        ("- \\[x", None),
        ("- before \\[x", Some("before ")),
    ];
    for (source, prefix) in cases {
        let document = streaming(source);
        assert_arena_integrity(&document);
        let MarkdownBlockKind::List { items, .. } = &root(&document, 0).kind else {
            panic!(
                "expected list for {source:?}, got {:?}",
                root(&document, 0).kind
            );
        };
        assert_eq!(items.len(), 1, "item count for {source:?}");
        let blocks = children(&document, &items[0].child_block_ids);
        match prefix {
            Some(prefix) => {
                assert_eq!(blocks.len(), 2, "blocks for {source:?}");
                assert_eq!(text(inlines(blocks[0])), prefix, "prefix for {source:?}");
                assert_eq!(
                    blocks[1].kind,
                    math_block("x", false),
                    "math for {source:?}"
                );
            }
            None => {
                assert_eq!(blocks.len(), 1, "blocks for {source:?}");
                assert_eq!(
                    blocks[0].kind,
                    math_block("x", false),
                    "math for {source:?}"
                );
            }
        }
    }

    // A list item that is not the streaming tail keeps its literal text.
    let document = streaming("- before $$x\n\n- other");
    assert_arena_integrity(&document);
    let MarkdownBlockKind::List { items, .. } = &root(&document, 0).kind else {
        panic!("expected list");
    };
    let first = children(&document, &items[0].child_block_ids);
    assert_eq!(text(inlines(first[0])), "before $$x");
    assert!(!document
        .blocks
        .iter()
        .any(|block| matches!(block.kind, MarkdownBlockKind::MathBlock { .. })));
}

#[test]
fn details_after_inline_prefix_rewrites_the_prefix_math() {
    // The prose before a hoisted <details> must go through the normal math
    // pre-pass instead of being copied out verbatim.
    let document = parse("Text \\(x\\) <details><summary>S</summary>body</details>\n");
    assert_arena_integrity(&document);
    assert_eq!(
        document.root_ids.len(),
        2,
        "prefix paragraph and details block"
    );
    let prefix = root(&document, 0);
    assert_eq!(text(inlines(prefix)), "Text x");
    assert!(
        inlines(prefix)
            .iter()
            .any(|span| matches!(&span.kind, InlineKind::Math { latex } if latex == "x")),
        "LaTeX math in the prefix must be rewritten"
    );
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 1).kind
    else {
        panic!(
            "expected details after the math prefix, got {:?}",
            root(&document, 1).kind
        );
    };
    assert_eq!(text(summary), "S");
    assert_eq!(
        text(inlines(children(&document, child_block_ids)[0])),
        "body"
    );

    // Dollar math keeps working, and inline code in the prefix stays code
    // instead of being rewritten.
    let document = parse("`c` and \\(y+1\\) <details><summary>S</summary>body</details>");
    assert_arena_integrity(&document);
    let prefix = root(&document, 0);
    assert_eq!(text(inlines(prefix)), "c and y+1");
    assert!(inlines(prefix)
        .iter()
        .any(|span| matches!(&span.kind, InlineKind::Code { value } if value == "c")));
    assert!(inlines(prefix)
        .iter()
        .any(|span| matches!(&span.kind, InlineKind::Math { latex } if latex == "y+1")));

    let document = parse("Text $x$ <details><summary>S</summary>body</details>");
    assert_arena_integrity(&document);
    assert_eq!(text(inlines(root(&document, 0))), "Text x");
    assert!(inlines(root(&document, 0))
        .iter()
        .any(|span| matches!(&span.kind, InlineKind::Math { latex } if latex == "x")));
    assert!(matches!(
        root(&document, 1).kind,
        MarkdownBlockKind::Details { .. }
    ));
}
