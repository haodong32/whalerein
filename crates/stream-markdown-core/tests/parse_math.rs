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
fn stray_backticks_in_separate_paragraphs_do_not_hide_latex_math() {
    // `next_backtick_closes` pairs runs document-wide, but CommonMark inline
    // code never crosses a blank line. Two literal stray backticks in separate
    // paragraphs must not make the `\(...\)` / `\[...\]` paragraph opaque to
    // the LaTeX rewrite.
    let source = "a ` b\n\n\\(x^2\\) and \\[y^2\\]\n\nc ` d\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    let kinds: Vec<&MarkdownBlockKind> = roots(&document).iter().map(|block| &block.kind).collect();
    assert_eq!(
        document.root_ids.len(),
        4,
        "expected paragraph + math paragraph + math block + paragraph, got {kinds:?}"
    );
    assert_eq!(text(inlines(root(&document, 0))), "a ` b");

    let math_paragraph = root(&document, 1);
    assert!(
        matches!(math_paragraph.kind, MarkdownBlockKind::Paragraph { .. }),
        "second root: {:?}",
        math_paragraph.kind
    );
    let spans = inlines(math_paragraph);
    assert_eq!(text(spans), "x^2 and ");
    assert!(
        spans
            .iter()
            .any(|span| matches!(&span.kind, InlineKind::Math { latex } if latex == "x^2")),
        "inline \\(x^2\\) must be rewritten to math: {spans:?}"
    );

    assert_eq!(
        root(&document, 2).kind,
        math_block("y^2", true),
        "\\[y^2\\] must become a closed display math block"
    );
    assert_eq!(text(inlines(root(&document, 3))), "c ` d");
}

#[test]
fn stray_backticks_in_quoted_paragraphs_do_not_hide_latex_math() {
    // Same class inside one blockquote: the quote's blank lines separate
    // paragraphs, so the literal backticks in the first and last quoted
    // paragraphs must not pair across the middle quoted formula paragraph.
    let source = "> a ` b\n>\n> \\(x^2\\)\n>\n> c ` d\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    let math_paragraph = document
        .blocks
        .iter()
        .find_map(|block| match &block.kind {
            MarkdownBlockKind::Paragraph { inlines }
                if inlines.iter().any(
                    |span| matches!(&span.kind, InlineKind::Math { latex } if latex == "x^2"),
                ) =>
            {
                Some(inlines)
            }
            _ => None,
        })
        .expect("the quoted \\(x^2\\) must be rewritten to inline math");
    assert_eq!(text(math_paragraph), "x^2");
    assert!(
        document.blocks.iter().any(|block| matches!(
            &block.kind,
            MarkdownBlockKind::Paragraph { inlines } if text(inlines) == "a ` b"
        )),
        "first quoted paragraph keeps its literal backtick"
    );
    assert!(
        document.blocks.iter().any(|block| matches!(
            &block.kind,
            MarkdownBlockKind::Paragraph { inlines } if text(inlines) == "c ` d"
        )),
        "last quoted paragraph keeps its literal backtick"
    );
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

// --- BUG-126: the LaTeX pre-pass must not rewrite `\(...\)`/`\[...\]` in
// Markdown/HTML slots that are not math prose: link/image destinations and
// titles, autolinks, reference definitions and inline raw HTML. In those slots
// `\(`/`\[` are CommonMark backslash escapes (decoded by pulldown) or literal
// raw-HTML text, so the rewrite corrupts URLs and emitted HTML.

fn math_off(streaming: bool) -> ParseOptions {
    ParseOptions {
        enable_math: false,
        streaming,
        ..ParseOptions::default()
    }
}

/// Every link destination and image URL in document order.
fn urls(document: &stream_markdown_core::MarkdownDocument) -> Vec<String> {
    let mut urls = Vec::new();
    for block in &document.blocks {
        if let MarkdownBlockKind::Paragraph { inlines } = &block.kind {
            for span in inlines {
                if let Some(link) = &span.link {
                    urls.push(link.url.clone());
                }
                if let InlineKind::Image { url, .. } = &span.kind {
                    urls.push(url.clone());
                }
            }
        }
    }
    // A link carries its destination on every span of its text (bold, math,
    // ...); keep one entry per adjacent link/image.
    urls.dedup();
    urls
}

/// Plain text of every paragraph block in arena order.
fn paragraph_texts(document: &stream_markdown_core::MarkdownDocument) -> Vec<String> {
    document
        .blocks
        .iter()
        .filter_map(|block| match &block.kind {
            MarkdownBlockKind::Paragraph { inlines } => Some(text(inlines)),
            _ => None,
        })
        .collect()
}

#[test]
fn link_and_image_destinations_do_not_rewrite_latex_delimiters() {
    let cases = [
        (
            "[x](https://example.com/a\\(b\\))",
            "https://example.com/a(b)",
        ),
        (
            "[x](https://example.com/a\\[b\\])",
            "https://example.com/a[b]",
        ),
        (
            "[x](https://example.com/a\\(b\\) \"title \\(y\\) here\")",
            "https://example.com/a(b)",
        ),
        (
            "[x](https://example.com \"title \\(y\\) here\")",
            "https://example.com",
        ),
        (
            "![alt](https://example.com/a\\(b\\).png)",
            "https://example.com/a(b).png",
        ),
        (
            "![alt](https://example.com/a\\[b\\].png)",
            "https://example.com/a[b].png",
        ),
        (
            "![alt](https://example.com/a\\(b\\).png \"title \\(y\\)\")",
            "https://example.com/a(b).png",
        ),
    ];
    for (source, expected) in cases {
        let control = parse_with(source, &math_off(false));
        assert_eq!(
            urls(&control),
            vec![expected.to_string()],
            "no-math control URL for {source:?}"
        );
        for (label, document) in [("settled", parse(source)), ("streaming", streaming(source))] {
            assert_arena_integrity(&document);
            assert_eq!(
                urls(&document),
                vec![expected.to_string()],
                "{label}: destination corrupted for {source:?}"
            );
            assert!(
                !document.blocks.iter().any(|block| matches!(
                    &block.kind,
                    MarkdownBlockKind::Paragraph { inlines }
                        if inlines.iter().any(|span| matches!(span.kind, InlineKind::Math { .. }))
                )),
                "{label}: destination/title must not become math for {source:?}"
            );
        }
    }
}

#[test]
fn reference_definitions_do_not_rewrite_latex_delimiters() {
    let cases = [
        (
            "[id]: https://example.com/a\\(b\\)\n\n[id]\n",
            "https://example.com/a(b)",
        ),
        (
            "[id]: https://example.com/a\\[b\\]\n\n[id]\n",
            "https://example.com/a[b]",
        ),
        (
            "[id]: https://example.com/a\\(b\\) \"title \\(y\\)\"\n\n[id]\n",
            "https://example.com/a(b)",
        ),
        (
            "[id]: <https://example.com/a\\(b\\)>\n\n[id]\n",
            "https://example.com/a(b)",
        ),
    ];
    for (source, expected) in cases {
        let control = parse_with(source, &math_off(false));
        assert_eq!(
            urls(&control),
            vec![expected.to_string()],
            "no-math control for {source:?}"
        );
        for (label, document) in [("settled", parse(source)), ("streaming", streaming(source))] {
            assert_arena_integrity(&document);
            assert_eq!(
                urls(&document),
                vec![expected.to_string()],
                "{label}: reference definition destination corrupted for {source:?}"
            );
            assert!(
                !document.blocks.iter().any(|block| matches!(
                    &block.kind,
                    MarkdownBlockKind::Paragraph { inlines }
                        if inlines.iter().any(|span| matches!(span.kind, InlineKind::Math { .. }))
                )),
                "{label}: reference definition must not contain math for {source:?}"
            );
        }
    }
}

#[test]
fn autolinks_do_not_rewrite_latex_delimiters() {
    for source in [
        "<https://example.com/a\\(b\\)>",
        "<https://example.com/a\\[b\\]>",
        "<mailto:a\\(b\\)@example.com>",
    ] {
        let control = parse_with(source, &math_off(false));
        let control_urls = urls(&control);
        assert!(
            !control_urls.is_empty(),
            "no-math control must parse an autolink for {source:?}"
        );
        let control_text = paragraph_texts(&control);
        for (label, document) in [("settled", parse(source)), ("streaming", streaming(source))] {
            assert_arena_integrity(&document);
            assert_eq!(
                urls(&document),
                control_urls,
                "{label}: autolink destination corrupted for {source:?}"
            );
            assert_eq!(
                paragraph_texts(&document),
                control_text,
                "{label}: visible autolink text corrupted for {source:?}"
            );
            assert!(
                !document.blocks.iter().any(|block| matches!(
                    &block.kind,
                    MarkdownBlockKind::Paragraph { inlines }
                        if inlines.iter().any(|span| matches!(span.kind, InlineKind::Math { .. }))
                )),
                "{label}: autolink must not become math for {source:?}"
            );
        }
    }
}

#[test]
fn inline_raw_html_attributes_do_not_rewrite_latex_delimiters() {
    let cases = [
        "text <a title=\"\\(x\\)\" href=\"u\">link</a> tail",
        "text <img alt=\"\\(x\\)\" src=\"u\"> tail",
        "text <a title=\"\\[x\\]\" data-y='\\(z\\)'>link</a> tail",
        "text <span data-math=\"\\(a+b\\)\">tail \\(y^2\\)</span>",
    ];
    for source in cases {
        let control = parse_with(source, &math_off(false));
        let control_text = paragraph_texts(&control);
        for (label, document) in [("settled", parse(source)), ("streaming", streaming(source))] {
            assert_arena_integrity(&document);
            let result = paragraph_texts(&document);
            if source.contains("tail \\(y^2\\)") {
                // Real math between tags still rewrites; the attribute on the
                // opening tag stays verbatim.
                assert_eq!(result.len(), 1, "{label}: {source:?}");
                assert_eq!(
                    control_text[0], "text <span data-math=\"\\(a+b\\)\">tail (y^2)</span>",
                    "{label}: no-math control text"
                );
                assert_eq!(
                    result[0], "text <span data-math=\"\\(a+b\\)\">tail y^2</span>",
                    "{label}: attribute mutated or math outside tags lost for {source:?}"
                );
                let has_math = document.blocks.iter().any(|block| matches!(
                    &block.kind,
                    MarkdownBlockKind::Paragraph { inlines }
                        if inlines.iter().any(|span| matches!(&span.kind, InlineKind::Math { latex } if latex == "y^2"))
                ));
                assert!(has_math, "{label}: math outside the tag must still parse");
            } else {
                assert_eq!(
                    result, control_text,
                    "{label}: inline raw HTML attribute rewritten for {source:?}"
                );
                assert!(
                    !document.blocks.iter().any(|block| matches!(
                        &block.kind,
                        MarkdownBlockKind::Paragraph { inlines }
                            if inlines.iter().any(|span| matches!(span.kind, InlineKind::Math { .. }))
                    )),
                    "{label}: inline raw HTML must not become math for {source:?}"
                );
            }
        }
    }
}

#[test]
fn math_outside_protected_slots_still_rewrites() {
    // Math in link text stays math; the destination keeps its escapes.
    let source = "[a \\(x\\) b](https://example.com/a\\(c\\)) and \\(y^2\\)";
    for (label, document) in [("settled", parse(source)), ("streaming", streaming(source))] {
        assert_arena_integrity(&document);
        assert_eq!(
            urls(&document),
            vec!["https://example.com/a(c)".to_string()],
            "{label}: destination corrupted"
        );
        let paragraph = root(&document, 0);
        let spans = inlines(paragraph);
        assert_eq!(text(spans), "a x b and y^2", "{label}: {spans:?}");
        for latex in ["x", "y^2"] {
            assert!(
                spans
                    .iter()
                    .any(|span| matches!(&span.kind, InlineKind::Math { latex: actual } if actual == latex)),
                "{label}: missing inline math {latex:?} in {spans:?}"
            );
        }
    }

    // Display math after a protected destination still becomes a math block.
    let source = "[x](https://example.com/a\\(b\\))\n\n\\[z^2\\]\n";
    for (label, document) in [("settled", parse(source)), ("streaming", streaming(source))] {
        assert_arena_integrity(&document);
        assert_eq!(
            urls(&document),
            vec!["https://example.com/a(b)".to_string()],
            "{label}: destination corrupted"
        );
        assert_eq!(
            root(&document, 1).kind,
            math_block("z^2", true),
            "{label}: display math after a link must still parse"
        );
    }
}

#[test]
fn streaming_partial_destinations_and_titles_keep_escaped_delimiters() {
    // Streaming frames cut while the destination/title or reference definition
    // is still incomplete must not transiently rewrite `\(...\)`/`\[...\]`.
    for source in [
        "[x](https://example.com/a\\(b\\)",
        "[x](https://example.com/a\\[b\\]",
        "[x](https://example.com/a\\(b\\) \"title \\(y",
        "[x](https://example.com/a\\(b\\) \"title \\[y",
        "[id]: https://example.com/a\\(b\\) \"title \\(y",
    ] {
        let control = parse_with(source, &math_off(true));
        let control_texts = paragraph_texts(&control);
        assert!(
            !control_texts.is_empty(),
            "no-math streaming control must have paragraph text for {source:?}"
        );
        let document = streaming(source);
        assert_arena_integrity(&document);
        assert_eq!(
            paragraph_texts(&document),
            control_texts,
            "streaming partial frame corrupted for {source:?}"
        );
        assert!(
            !document.blocks.iter().any(|block| matches!(
                &block.kind,
                MarkdownBlockKind::Paragraph { inlines }
                    if inlines.iter().any(|span| matches!(span.kind, InlineKind::Math { .. }))
            )),
            "an incomplete destination/title/definition must not become math for {source:?}"
        );
    }
}

#[test]
fn unterminated_inline_slots_match_no_math_control_in_settled_and_streaming() {
    // Streaming prefixes cut inside an inline autolink, raw-HTML tag,
    // comment, CDATA, processing instruction or declaration must not rewrite
    // `\(...\)`/`\[...\]` inside the still-open construct: the partial frame
    // stays byte-identical to the no-math control until the construct closes.
    for source in [
        "<https://e/a\\(b\\)",
        "<https://e/a\\[b\\]",
        "text <a title=\"\\(x\\)",
        "text <img alt='\\(x\\)'",
        "a <!-- \\(x\\)",
        "a <![CDATA[ \\(x\\)",
        "a <? \\(x\\)",
        "a <!DOCTYPE \\(x\\)",
    ] {
        for (label, streaming_mode) in [("settled", false), ("streaming", true)] {
            let control = parse_with(source, &math_off(streaming_mode));
            let control_texts = paragraph_texts(&control);
            assert!(
                !control_texts.is_empty(),
                "{label}: no-math control must have paragraph text for {source:?}"
            );
            let options = ParseOptions {
                streaming: streaming_mode,
                ..ParseOptions::default()
            };
            let document = parse_with(source, &options);
            assert_arena_integrity(&document);
            assert_eq!(
                paragraph_texts(&document),
                control_texts,
                "{label}: unterminated inline slot corrupted for {source:?}"
            );
            assert!(
                !document.blocks.iter().any(|block| matches!(
                    &block.kind,
                    MarkdownBlockKind::Paragraph { inlines }
                        if inlines.iter().any(|span| matches!(span.kind, InlineKind::Math { .. }))
                )),
                "{label}: an unterminated inline slot must not become math for {source:?}"
            );
        }
    }
}
