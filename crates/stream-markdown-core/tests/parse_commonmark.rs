//! CommonMark + GFM golden tests for the arena IR.

mod common;

use common::*;
use stream_markdown_core::{
    AlertKind, InlineKind, InlineStyle, MarkdownBlock, MarkdownBlockKind, ParseOptions,
    TableAlignment,
};

#[test]
fn empty_documents_produce_an_empty_arena() {
    for text in ["", "   \n\n\t\n"] {
        let document = parse(text);
        assert!(document.blocks.is_empty());
        assert!(document.root_ids.is_empty());
        assert_arena_integrity(&document);
    }
}

#[test]
fn parses_all_heading_levels_including_setext() {
    let source = "# One\n\n## Two\n\n### Three\n\n#### Four\n\n##### Five\n\n###### Six\n\nSetext one\n===\n\nSetext two\n---\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    let levels: Vec<u8> = document
        .blocks
        .iter()
        .map(|block| match &block.kind {
            MarkdownBlockKind::Heading { level, .. } => *level,
            other => panic!("expected heading, got {other:?}"),
        })
        .collect();
    assert_eq!(levels, vec![1, 2, 3, 4, 5, 6, 1, 2]);
    let texts: Vec<String> = document
        .blocks
        .iter()
        .map(|block| text(inlines(block)))
        .collect();
    assert_eq!(texts[0], "One");
    assert_eq!(texts[6], "Setext one");
    assert_eq!(texts[7], "Setext two");
}

#[test]
fn parses_inline_styles_links_and_images() {
    let source = "**bold** *italic* ~~gone~~ `code` [site](https://example.com) [bad](javascript:alert(1))\n![pic *em* text](https://img.example/x.png)";
    let document = parse(source);
    assert_arena_integrity(&document);
    let block = &document.blocks[0];
    let spans = inlines(block);
    let bold = spans
        .iter()
        .find(|span| matches!(&span.kind, InlineKind::Text { value } if value == "bold"))
        .expect("bold span");
    assert_eq!(
        bold.style,
        InlineStyle {
            bold: true,
            italic: false,
            strikethrough: false
        }
    );
    let italic = spans
        .iter()
        .find(|span| matches!(&span.kind, InlineKind::Text { value } if value == "italic"))
        .expect("italic span");
    assert!(italic.style.italic);
    let gone = spans
        .iter()
        .find(|span| matches!(&span.kind, InlineKind::Text { value } if value == "gone"))
        .expect("strikethrough span");
    assert!(gone.style.strikethrough);
    let code = spans
        .iter()
        .find(|span| matches!(&span.kind, InlineKind::Code { value } if value == "code"))
        .expect("inline code");
    assert!(code.link.is_none());

    let site = spans
        .iter()
        .find(|span| matches!(&span.kind, InlineKind::Text { value } if value == "site"))
        .expect("link text");
    let link = site.link.as_ref().expect("link");
    assert_eq!(link.url, "https://example.com");
    assert!(link.allowed);

    let bad = spans
        .iter()
        .find(|span| matches!(&span.kind, InlineKind::Text { value } if value == "bad"))
        .expect("bad link text");
    let link = bad.link.as_ref().expect("link");
    assert_eq!(link.url, "javascript:alert(1)");
    assert!(!link.allowed);

    let image = spans
        .iter()
        .find(|span| matches!(&span.kind, InlineKind::Image { .. }))
        .expect("image");
    match &image.kind {
        InlineKind::Image { alt, url } => {
            assert_eq!(alt, "pic em text");
            assert_eq!(url, "https://img.example/x.png");
        }
        _ => unreachable!(),
    }
}

#[test]
fn code_blocks_keep_raw_fence_language_and_marker_only_diffs() {
    let source =
        "```Rust title=\"x\"\nfn main() {}\n```\n\n~~~python\nprint(1)\n~~~\n\n    indented\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    let codes: Vec<&MarkdownBlock> = document
        .blocks
        .iter()
        .filter(|block| matches!(block.kind, MarkdownBlockKind::Code { .. }))
        .collect();
    assert_eq!(codes.len(), 3);
    match &codes[0].kind {
        MarkdownBlockKind::Code {
            language,
            content,
            is_closed,
            ..
        } => {
            assert_eq!(language.as_deref(), Some("Rust"));
            assert_eq!(content, "fn main() {}\n");
            assert!(is_closed);
        }
        _ => unreachable!(),
    }
    match &codes[1].kind {
        MarkdownBlockKind::Code {
            language, content, ..
        } => {
            assert_eq!(language.as_deref(), Some("python"));
            assert_eq!(content, "print(1)\n");
        }
        _ => unreachable!(),
    }
    match &codes[2].kind {
        MarkdownBlockKind::Code {
            language, content, ..
        } => {
            assert!(language.is_none());
            assert_eq!(content, "indented\n");
        }
        _ => unreachable!(),
    }
}

#[test]
fn fenced_code_with_blank_lines_parses_and_preserves_content() {
    // Regression: an empty line inside a fence used to make the source scanner
    // spin forever. Parsing must terminate and keep the code byte-for-byte.
    let cases = [
        ("```\na\n\nb\n```\n", "a\n\nb\n"),
        ("```\n\n\n\nx\n```\n", "\n\n\nx\n"),
        ("```\n\na\n```\n", "\na\n"),
        ("```\na\n\n```\n", "a\n\n"),
        ("```\n\n```\n", "\n"),
        ("~~~\na\n\nb\n~~~\n", "a\n\nb\n"),
        (
            "````\n\n```\nnested\n```\n\n````\n",
            "\n```\nnested\n```\n\n",
        ),
        ("```\na\n\n", "a\n\n"),
        ("```\n", ""),
    ];
    for (source, expected) in cases {
        let document = parse(source);
        assert_arena_integrity(&document);
        assert_eq!(document.root_ids.len(), 1, "single fence for {source:?}");
        match &root(&document, 0).kind {
            MarkdownBlockKind::Code {
                content, is_closed, ..
            } => {
                assert_eq!(content, expected, "content for {source:?}");
                assert!(is_closed, "non-streaming fences are closed: {source:?}");
            }
            other => panic!("expected code block, got {other:?}"),
        }
    }
}

#[test]
fn long_runs_of_blank_lines_inside_a_fence_terminate() {
    let mut source = String::from("```\n");
    for _ in 0..200 {
        source.push('\n');
    }
    source.push_str("x\n```\n");
    let document = parse(&source);
    assert_arena_integrity(&document);
    match &root(&document, 0).kind {
        MarkdownBlockKind::Code { content, .. } => {
            let expected = format!("{}x\n", "\n".repeat(200));
            assert_eq!(content, &expected);
        }
        other => panic!("expected code block, got {other:?}"),
    }
}

#[test]
fn parses_nested_ordered_lists_and_task_items() {
    let source = "3. alpha\n   - nested\n4. beta\n\n- [x] done\n- [ ] todo\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    assert_eq!(document.root_ids.len(), 2);
    let list = root(&document, 0);
    match &list.kind {
        MarkdownBlockKind::List {
            ordered,
            start_index,
            items,
        } => {
            assert!(ordered);
            assert_eq!(*start_index, 3);
            assert_eq!(items.len(), 2);
            let first_children = children(&document, &items[0].child_block_ids);
            assert_eq!(first_children.len(), 2, "paragraph + nested list");
            assert!(matches!(
                first_children[0].kind,
                MarkdownBlockKind::Paragraph { .. }
            ));
            match &first_children[1].kind {
                MarkdownBlockKind::List { ordered, items, .. } => {
                    assert!(!ordered);
                    assert_eq!(items.len(), 1);
                }
                other => panic!("expected nested list, got {other:?}"),
            }
            assert_eq!(items[0].checked, None);
        }
        other => panic!("expected ordered list, got {other:?}"),
    }
    let tasks = root(&document, 1);
    match &tasks.kind {
        MarkdownBlockKind::List {
            ordered,
            start_index,
            items,
        } => {
            assert!(!ordered);
            assert_eq!(*start_index, 1);
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].checked, Some(true));
            assert_eq!(items[1].checked, Some(false));
            let first = children(&document, &items[0].child_block_ids);
            assert_eq!(text(inlines(first[0])), "done");
        }
        other => panic!("expected task list, got {other:?}"),
    }
}

#[test]
fn parses_tight_list_items_without_paragraph_tags() {
    // Tight items are emitted without `Paragraph` events by pulldown-cmark;
    // the builder has to materialise an implicit paragraph.
    let document = parse("- one\n- two\n");
    assert_arena_integrity(&document);
    let list = root(&document, 0);
    match &list.kind {
        MarkdownBlockKind::List { items, .. } => {
            assert_eq!(items.len(), 2);
            for (item, expected) in items.iter().zip(["one", "two"]) {
                let blocks = children(&document, &item.child_block_ids);
                assert_eq!(blocks.len(), 1);
                assert!(matches!(
                    blocks[0].kind,
                    MarkdownBlockKind::Paragraph { .. }
                ));
                assert_eq!(text(inlines(blocks[0])), expected);
            }
        }
        _ => unreachable!(),
    }
}

#[test]
fn parses_quotes_with_child_blocks_and_nesting() {
    let source = "> # Header\n> body\n>\n> - item\n>\n> > inner\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    let quote = root(&document, 0);
    match &quote.kind {
        MarkdownBlockKind::Quote {
            alert,
            child_block_ids,
        } => {
            assert_eq!(*alert, None);
            let blocks = children(&document, child_block_ids);
            assert!(matches!(
                blocks[0].kind,
                MarkdownBlockKind::Heading { level: 1, .. }
            ));
            assert!(matches!(
                blocks[1].kind,
                MarkdownBlockKind::Paragraph { .. }
            ));
            assert!(matches!(
                blocks[2].kind,
                MarkdownBlockKind::List { ordered: false, .. }
            ));
            assert!(matches!(blocks[3].kind, MarkdownBlockKind::Quote { .. }));
        }
        _ => unreachable!(),
    }
}

#[test]
fn parses_tables_with_alignment_escaped_pipes_and_cell_breaks() {
    let source = "| left | center | right |\n|:-----|:------:|------:|\n| a | `x\\|y` | z<br>w |\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    let table = &document.blocks[0];
    match &table.kind {
        MarkdownBlockKind::Table {
            alignments,
            headers,
            rows,
        } => {
            assert_eq!(
                *alignments,
                vec![
                    TableAlignment::Left,
                    TableAlignment::Center,
                    TableAlignment::Right
                ]
            );
            assert_eq!(headers.len(), 3);
            assert_eq!(text(&headers[2]), "right");
            assert_eq!(rows.len(), 1);
            let row = &rows[0];
            assert_eq!(row.len(), 3);
            let code = row[1]
                .iter()
                .find(|span| matches!(span.kind, InlineKind::Code { .. }))
                .expect("inline code in cell");
            assert!(matches!(&code.kind, InlineKind::Code { value } if value == "x|y"));
            let kinds: Vec<&InlineKind> = row[2].iter().map(|span| &span.kind).collect();
            assert!(kinds
                .iter()
                .any(|kind| matches!(kind, InlineKind::HardBreak)));
            assert_eq!(text(&row[2]), "z\nw");
        }
        other => panic!("expected table, got {other:?}"),
    }
}

#[test]
fn parses_footnote_definitions_and_references() {
    let source = "ref[^a]\n\n[^a]: note text\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    assert_eq!(document.root_ids.len(), 2);
    let paragraph = root(&document, 0);
    let spans = inlines(paragraph);
    assert!(spans
        .iter()
        .any(|span| matches!(&span.kind, InlineKind::FootnoteRef { label } if label == "a")));
    let definition = root(&document, 1);
    match &definition.kind {
        MarkdownBlockKind::FootnoteDefinition {
            label,
            child_block_ids,
        } => {
            assert_eq!(label, "a");
            let blocks = children(&document, child_block_ids);
            assert_eq!(blocks.len(), 1);
            assert_eq!(text(inlines(blocks[0])), "note text");
        }
        other => panic!("expected footnote definition, got {other:?}"),
    }
}

#[test]
fn parses_soft_and_hard_breaks() {
    let source = "soft\nline\n\nhard  \nline\n\nbackslash\\\nbreak\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    let paragraphs: Vec<&MarkdownBlock> = document
        .blocks
        .iter()
        .filter(|block| matches!(block.kind, MarkdownBlockKind::Paragraph { .. }))
        .collect();
    assert_eq!(paragraphs.len(), 3);
    let soft = inlines(paragraphs[0]);
    assert!(soft
        .iter()
        .any(|span| matches!(span.kind, InlineKind::SoftBreak)));
    let hard = inlines(paragraphs[1]);
    assert!(hard
        .iter()
        .any(|span| matches!(span.kind, InlineKind::HardBreak)));
    let backslash = inlines(paragraphs[2]);
    assert!(backslash
        .iter()
        .any(|span| matches!(span.kind, InlineKind::HardBreak)));
}

#[test]
fn parses_rules() {
    let document = parse("---\n\n***\n\n___\n");
    assert_arena_integrity(&document);
    assert_eq!(document.root_ids.len(), 3);
    for block in roots(&document) {
        assert!(matches!(block.kind, MarkdownBlockKind::Rule));
    }
}

#[test]
fn passes_other_raw_html_through_as_safe_text() {
    let source = "<div class=\"box\">raw <b>html</b></div>\n\ninline <span>tag</span> text\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    let first = root(&document, 0);
    assert!(matches!(first.kind, MarkdownBlockKind::Paragraph { .. }));
    assert_eq!(
        text(inlines(first)),
        "<div class=\"box\">raw <b>html</b></div>"
    );
    let second = root(&document, 1);
    assert_eq!(text(inlines(second)), "inline <span>tag</span> text");
}

#[test]
fn normalises_br_tags_to_hard_breaks() {
    let document = parse("a<br>b<br/>c<br />d\n");
    assert_arena_integrity(&document);
    let spans = inlines(root(&document, 0));
    let hard_breaks = spans
        .iter()
        .filter(|span| matches!(span.kind, InlineKind::HardBreak))
        .count();
    assert_eq!(hard_breaks, 3);
    assert_eq!(text(spans), "a\nb\nc\nd");
}

#[test]
fn options_can_disable_tables_and_tasklists() {
    let table_source = "| a | b |\n| - | - |\n| 1 | 2 |\n";
    let options = ParseOptions {
        enable_tables: false,
        ..ParseOptions::default()
    };
    let document = parse_with(table_source, &options);
    assert!(document
        .blocks
        .iter()
        .all(|block| !matches!(block.kind, MarkdownBlockKind::Table { .. })));

    let task_source = "- [x] done\n";
    let options = ParseOptions {
        enable_tasklists: false,
        ..ParseOptions::default()
    };
    let document = parse_with(task_source, &options);
    let list = root(&document, 0);
    match &list.kind {
        MarkdownBlockKind::List { items, .. } => {
            assert_eq!(items[0].checked, None);
            let blocks = children(&document, &items[0].child_block_ids);
            assert_eq!(text(inlines(blocks[0])), "[x] done");
        }
        other => panic!("expected list, got {other:?}"),
    }
}

#[test]
fn nesting_cap_flattens_deep_containers() {
    let options = ParseOptions {
        max_nesting_depth: 2,
        ..ParseOptions::default()
    };
    let source = "> > > deep quote\n";
    let document = parse_with(source, &options);
    assert_arena_integrity(&document);
    let mut quote_depth = 0;
    let mut cursor = document.root_ids.clone();
    while let Some(id) = cursor.first().copied() {
        match &document.blocks[id as usize].kind {
            MarkdownBlockKind::Quote {
                child_block_ids, ..
            } => {
                quote_depth += 1;
                cursor = child_block_ids.clone();
            }
            MarkdownBlockKind::Paragraph { inlines } => {
                assert_eq!(text(inlines), "deep quote");
                break;
            }
            other => panic!("unexpected block in flattened quote: {other:?}"),
        }
    }
    assert_eq!(quote_depth, 2);
}

#[test]
fn disabled_alerts_keep_the_marker_as_text() {
    let options = ParseOptions {
        enable_alerts: false,
        ..ParseOptions::default()
    };
    let document = parse_with("> [!NOTE]\n> body\n", &options);
    assert_arena_integrity(&document);
    match &root(&document, 0).kind {
        MarkdownBlockKind::Quote {
            alert,
            child_block_ids,
        } => {
            assert_eq!(*alert, None);
            let blocks = children(&document, child_block_ids);
            assert_eq!(text(inlines(blocks[0])), "[!NOTE]\nbody");
        }
        other => panic!("expected quote, got {other:?}"),
    }
}

#[test]
fn all_five_alert_flavours_are_detected_and_stripped() {
    let cases = [
        ("NOTE", AlertKind::Note),
        ("TIP", AlertKind::Tip),
        ("IMPORTANT", AlertKind::Important),
        ("WARNING", AlertKind::Warning),
        ("CAUTION", AlertKind::Caution),
    ];
    for (marker, expected) in cases {
        let source = format!("> [!{marker}]\n> body text\n");
        let document = parse(&source);
        assert_arena_integrity(&document);
        match &root(&document, 0).kind {
            MarkdownBlockKind::Quote {
                alert,
                child_block_ids,
            } => {
                assert_eq!(*alert, Some(expected), "marker {marker}");
                let blocks = children(&document, child_block_ids);
                assert_eq!(blocks.len(), 1);
                assert_eq!(text(inlines(blocks[0])), "body text");
            }
            other => panic!("expected quote, got {other:?}"),
        }
    }
}

#[test]
fn alert_marker_alone_leaves_an_empty_quote() {
    let document = parse("> [!TIP]\n");
    assert_arena_integrity(&document);
    match &root(&document, 0).kind {
        MarkdownBlockKind::Quote {
            alert,
            child_block_ids,
        } => {
            assert_eq!(*alert, Some(AlertKind::Tip));
            assert!(child_block_ids.is_empty());
        }
        other => panic!("expected quote, got {other:?}"),
    }
}

#[test]
fn inline_alert_markers_are_not_alerts() {
    let document = parse("> [!WARNING] careful now\n");
    assert_arena_integrity(&document);
    let quote = root(&document, 0);
    match &quote.kind {
        MarkdownBlockKind::Quote { alert, .. } => assert_eq!(*alert, None),
        other => panic!("expected quote, got {other:?}"),
    }
    let MarkdownBlockKind::Quote {
        child_block_ids, ..
    } = &quote.kind
    else {
        unreachable!()
    };
    let blocks = children(&document, child_block_ids);
    assert_eq!(text(inlines(blocks[0])), "[!WARNING] careful now");
}

#[test]
fn details_blocks_are_recursive_and_other_html_stays_text() {
    let source = "<details>\n<summary>Sum <b>bold</b></summary>\n\nBody **bold**\n\n</details>\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    let details = root(&document, 0);
    match &details.kind {
        MarkdownBlockKind::Details {
            summary,
            child_block_ids,
        } => {
            assert_eq!(text(summary), "Sum <b>bold</b>");
            let blocks = children(&document, child_block_ids);
            assert_eq!(blocks.len(), 1);
            assert_eq!(text(inlines(blocks[0])), "Body bold");
            let bold = inlines(blocks[0])
                .iter()
                .find(|span| matches!(&span.kind, InlineKind::Text { value } if value == "bold"))
                .expect("bold body span");
            assert!(bold.style.bold);
        }
        other => panic!("expected details, got {other:?}"),
    }
}

/// A hoisted `<details>` must never leave its internal placeholder fence
/// visible, and a `<summary>` indented as HTML inside the block must stay the
/// label.
///
/// Before the fix, a bare inline HTML tag prefix (`<b>`, `</script>`, a
/// previous `</pre>` line) started a raw HTML block that swallowed the
/// placeholder fence, so the rendered text literally contained
/// `__smkd_details_<hash>_0__`. Separately, a four-space indented `<summary>`
/// directly after a lone `<details>` line was treated as indented code by the
/// body-relative protection scan: the summary came back empty and the
/// `<summary>` markup leaked into the body text.
#[test]
fn details_prefix_html_and_indented_summary_do_not_leak_or_lose_the_label() {
    for (source, expected_summary) in [
        ("<b><details><summary>S</summary>body</details>", "S"),
        ("</script><details><summary>S</summary>body</details>", "S"),
        ("</pre>\n<details><summary>S</summary>body</details>", "S"),
        (
            "<details>\n    <summary>Title</summary>\n    content\n</details>\n",
            "Title",
        ),
    ] {
        let document = parse(source);
        assert_arena_integrity(&document);
        let rendered = format!("{document:?}");
        assert!(
            !rendered.contains("__smkd_details_"),
            "internal details placeholder leaked for {source:?}: {rendered}"
        );
        let summary = document.blocks.iter().find_map(|block| match &block.kind {
            MarkdownBlockKind::Details { summary, .. } => Some(text(summary)),
            _ => None,
        });
        assert_eq!(
            summary.as_deref(),
            Some(expected_summary),
            "details summary for {source:?}: {rendered}"
        );
    }
}

/// A text prefix that would become an unclosed fenced code block on its own
/// line must not be hoisted: the placeholder fence would sit inside that code
/// block and leak as literal text. The line stays ordinary Markdown text.
#[test]
fn details_after_a_fence_like_prefix_is_not_hoisted() {
    for source in [
        "``````<span><details>```rust\nb$`````</details >",
        "```<DETAILS></script>~~``x</summary></details >",
    ] {
        let document = parse(source);
        assert_arena_integrity(&document);
        let rendered = format!("{document:?}");
        assert!(
            !rendered.contains("__smkd_details_"),
            "placeholder leaked through a fence-like prefix for {source:?}: {rendered}"
        );
        assert!(
            !document
                .blocks
                .iter()
                .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
            "fence-like prefix must not hoist details for {source:?}: {rendered}"
        );
    }
}

#[test]
fn one_line_details_and_nested_details_parse() {
    let source = "<details><summary>Outer</summary>before <details><summary>Inner</summary>inside</details> after</details>";
    let document = parse(source);
    assert_arena_integrity(&document);
    let outer = root(&document, 0);
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &outer.kind
    else {
        panic!("expected details, got {:?}", outer.kind);
    };
    assert_eq!(text(summary), "Outer");
    let blocks = children(&document, child_block_ids);
    assert_eq!(
        blocks.len(),
        3,
        "before, inner details and after must survive"
    );
    assert_eq!(text(inlines(blocks[0])), "before");
    assert!(matches!(blocks[1].kind, MarkdownBlockKind::Details { .. }));
    assert_eq!(text(inlines(blocks[2])), "after");
    let inner = blocks
        .iter()
        .find(|block| matches!(block.kind, MarkdownBlockKind::Details { .. }))
        .expect("nested details");
    let MarkdownBlockKind::Details {
        summary: inner_summary,
        child_block_ids: inner_children,
    } = &inner.kind
    else {
        unreachable!()
    };
    assert_eq!(text(inner_summary), "Inner");
    let inner_blocks = children(&document, inner_children);
    assert_eq!(text(inlines(inner_blocks[0])), "inside");
}

#[test]
fn details_after_an_unterminated_tag_quote_still_parse() {
    for source in [
        // A plain-text pseudo tag with an unclosed quoted attribute before a
        // real details block must not abort the structural HTML scan.
        "<a title='x\n\n<details><summary>S</summary>Body</details>",
        // An angle-bracket autolink whose URL contains an apostrophe.
        "See <https://example.com/user's-guide>.\n\n<details><summary>S</summary>Body</details>",
        // The same unterminated quote inside a details body must not hide the
        // summary or closing tag.
        "<details><span title='x\n<summary>S</summary>Body</details>",
    ] {
        let document = parse(source);
        assert_arena_integrity(&document);
        let details: Vec<&MarkdownBlock> = document
            .blocks
            .iter()
            .filter(|block| matches!(block.kind, MarkdownBlockKind::Details { .. }))
            .collect();
        assert!(
            !details.is_empty(),
            "details block was suppressed after malformed/link-like tag for {source:?}: {:?}",
            document.blocks
        );
        let MarkdownBlockKind::Details { summary, .. } = &details[0].kind else {
            unreachable!()
        };
        assert_eq!(text(summary), "S", "summary for {source:?}");
    }
}

#[test]
fn unclosed_summary_preserves_the_whole_details_body() {
    let source = "<details><summary>Title\nBody text here\n</details>";
    let document = parse(source);
    assert_arena_integrity(&document);
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 0).kind
    else {
        panic!("expected details, got {:?}", root(&document, 0).kind);
    };
    assert_eq!(text(summary), "", "an unclosed <summary> is not a summary");
    let body: String = children(&document, child_block_ids)
        .iter()
        .map(|block| text(inlines(block)))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        body, "Title\nBody text here",
        "an unclosed <summary> tag must not consume body bytes"
    );
}

#[test]
fn a_summary_prefixed_tag_is_not_treated_as_summary() {
    let source = "<details><summaryfoo>Note</summaryfoo>Body</details>";
    let document = parse(source);
    assert_arena_integrity(&document);
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 0).kind
    else {
        panic!("expected details, got {:?}", root(&document, 0).kind);
    };
    assert_eq!(text(summary), "", "<summaryfoo> is not a summary tag");
    let body: String = children(&document, child_block_ids)
        .iter()
        .map(|block| text(inlines(block)))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        body, "<summaryfoo>Note</summaryfoo>Body",
        "a summary-prefixed tag must stay in the body without losing text"
    );
}

#[test]
fn summary_tags_inside_inline_code_are_not_structure() {
    let source = "<details>Use `<summary>foo</summary>` here</details>";
    let document = parse(source);
    assert_arena_integrity(&document);
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 0).kind
    else {
        panic!("expected details, got {:?}", root(&document, 0).kind);
    };
    assert_eq!(
        text(summary),
        "",
        "a <summary> tag inside inline code is an example, not structure"
    );
    let blocks = children(&document, child_block_ids);
    assert_eq!(blocks.len(), 1, "one body paragraph");
    assert_eq!(text(inlines(blocks[0])), "Use <summary>foo</summary> here");
    assert!(
        inlines(blocks[0]).iter().any(
            |span| matches!(&span.kind, InlineKind::Code { value } if value == "<summary>foo</summary>")
        ),
        "the inline code span must stay intact in the body"
    );
}

#[test]
fn summary_tags_inside_fenced_code_are_not_structure() {
    let source = "<details>\n\n```html\n<summary>fake</summary>\n```\n\nBody\n\n</details>";
    let document = parse(source);
    assert_arena_integrity(&document);
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 0).kind
    else {
        panic!("expected details, got {:?}", root(&document, 0).kind);
    };
    assert_eq!(
        text(summary),
        "",
        "a <summary> tag inside fenced code is not structure"
    );
    let blocks = children(&document, child_block_ids);
    assert!(
        blocks.iter().any(|block| matches!(
            &block.kind,
            MarkdownBlockKind::Code { content, .. } if content == "<summary>fake</summary>\n"
        )),
        "the fenced code block must stay intact in the body: {blocks:?}"
    );
    assert!(
        blocks
            .iter()
            .any(|block| matches!(&block.kind, MarkdownBlockKind::Paragraph { inlines } if text(inlines) == "Body")),
        "the body paragraph must survive: {blocks:?}"
    );
}

#[test]
fn details_body_inline_code_tags_do_not_count_as_nesting() {
    let cases = [
        (
            "<details><summary>S</summary>Use `<details>` here.</details>",
            vec!["<details>"],
        ),
        (
            "<details><summary>S</summary>Close `</details>` first.</details>",
            vec!["</details>"],
        ),
        (
            "<details><summary>S</summary>Close `</details>` then open `<details>`.</details>",
            vec!["</details>", "<details>"],
        ),
    ];
    for (source, expected_codes) in cases {
        let document = parse(source);
        assert_arena_integrity(&document);
        assert_eq!(
            document.root_ids.len(),
            1,
            "one details root for {source:?}"
        );
        let MarkdownBlockKind::Details {
            summary,
            child_block_ids,
        } = &root(&document, 0).kind
        else {
            panic!(
                "expected details for {source:?}, got {:?}",
                root(&document, 0).kind
            );
        };
        assert_eq!(text(summary), "S");
        let blocks = children(&document, child_block_ids);
        assert_eq!(blocks.len(), 1, "one body paragraph for {source:?}");
        let codes: Vec<&str> = inlines(blocks[0])
            .iter()
            .filter_map(|span| match &span.kind {
                InlineKind::Code { value } => Some(value.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(codes, expected_codes, "inline code spans for {source:?}");
    }
}

#[test]
fn details_body_fenced_code_tags_do_not_count_as_nesting() {
    let source = "<details><summary>S</summary>\n\n```html\n<details>\n```\n\nBody\n\n</details>\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    assert_eq!(document.root_ids.len(), 1);
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 0).kind
    else {
        panic!("expected details, got {:?}", root(&document, 0).kind);
    };
    assert_eq!(text(summary), "S");
    let blocks = children(&document, child_block_ids);
    assert_eq!(blocks.len(), 2, "fenced code plus body paragraph");
    match &blocks[0].kind {
        MarkdownBlockKind::Code { content, .. } => assert_eq!(content, "<details>\n"),
        other => panic!("expected code block, got {other:?}"),
    }
    assert_eq!(text(inlines(blocks[1])), "Body");
}

#[test]
fn details_body_raw_text_html_tags_do_not_close_or_nest_details() {
    for (source, expected_body) in [
        (
            "<details><summary>S</summary>\n<pre>\n</details>\n</pre>\n</details>\n",
            "<pre>\n</details>\n</pre>",
        ),
        (
            "<details><summary>S</summary>\n<script>\nconst markup = \"</details>\";\n</script>\n</details>\n",
            "<script>\nconst markup = \"</details>\";\n</script>",
        ),
        (
            "<details><summary>S</summary>\n<style>\n</details>\n</style>\n</details>\n",
            "<style>\n</details>\n</style>",
        ),
        (
            "<details><summary>S</summary>\n<textarea>\n</details>\n</textarea>\n</details>\n",
            "<textarea>\n</details>\n</textarea>",
        ),
        // HTML block type 3: processing instructions end at `?>`.
        (
            "<details><summary>S</summary>\n<?xml version=\"1.0\"\n</details>\n?>\n</details>\n",
            "<?xml version=\"1.0\"\n</details>\n?>",
        ),
        // HTML block type 4: declarations end on the line containing `>`, so
        // the closing line also carries the `</details>` bait.
        (
            "<details><summary>S</summary>\n<!DOCTYPE html\n</details>>\n</details>\n",
            "<!DOCTYPE html\n</details>>",
        ),
        // HTML block type 5: CDATA sections end at `]]>`.
        (
            "<details><summary>S</summary>\n<![CDATA[ </details> ]]>\n</details>\n",
            "<![CDATA[ </details> ]]>",
        ),
    ] {
        let document = parse(source);
        assert_arena_integrity(&document);
        assert_eq!(document.root_ids.len(), 1, "root count for {source:?}");
        let MarkdownBlockKind::Details {
            summary,
            child_block_ids,
        } = &root(&document, 0).kind
        else {
            panic!("expected one details root for {source:?}, got {:?}", root(&document, 0).kind);
        };
        assert_eq!(text(summary), "S", "summary for {source:?}");
        let body = children(&document, child_block_ids)
            .iter()
            .map(|block| match &block.kind {
                MarkdownBlockKind::Paragraph { inlines } => text(inlines),
                MarkdownBlockKind::Code { content, .. } => content.clone(),
                other => panic!("unexpected raw HTML body block for {source:?}: {other:?}"),
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(body, expected_body, "details body for {source:?}");
        assert!(
            !children(&document, child_block_ids)
                .iter()
                .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
            "raw text HTML tags must not become nested details for {source:?}: {body:?}"
        );
    }
}

/// A raw-text HTML block that shares a protected range with preceding code
/// lines must still expose a closing `</details>` that follows its end marker.
///
/// The protected-range scan trims a range at the raw-text end marker. When a
/// fenced or indented code line precedes that raw HTML in the same protected
/// run (no blank line between them), the end marker is not at the range start;
/// the region must still become one `Details` block whose body keeps both the
/// code and the raw HTML literal.
#[test]
fn details_after_code_and_raw_text_html_still_extracts() {
    for (source, expected_code, expected_raw) in [
        (
            "<details>\n<summary>S</summary>\n```\ncode\n```\n<pre>raw</pre></details>\n",
            "code\n",
            "<pre>raw</pre>",
        ),
        (
            "<details>\n<summary>S</summary>\n```\ncode\n```\n<pre>\nraw\n</pre></details>\n",
            "code\n",
            "<pre>\nraw\n</pre>",
        ),
        (
            "<details>\n<summary>S</summary>\ntext\n\n    indented\n<pre>raw</pre></details>\n",
            "indented\n",
            "<pre>raw</pre>",
        ),
        (
            "<details>\n<summary>S</summary>\n```\ncode\n```\n<script>const markup = \"</details>\";</script></details>\n",
            "code\n",
            "<script>const markup = \"</details>\";</script>",
        ),
        (
            "<details>\n<summary>S</summary>\n```\ncode\n```\n<!-- </details> --></details>\n",
            "code\n",
            "<!-- </details> -->",
        ),
    ] {
        let document = parse(source);
        assert_arena_integrity(&document);
        assert_eq!(document.root_ids.len(), 1, "root count for {source:?}");
        let MarkdownBlockKind::Details {
            summary,
            child_block_ids,
        } = &root(&document, 0).kind
        else {
            panic!(
                "top-level details with code and raw text must extract for {source:?}, got {:?}",
                root(&document, 0).kind
            );
        };
        assert_eq!(text(summary), "S", "summary for {source:?}");
        let blocks = children(&document, child_block_ids);
        assert!(
            blocks.iter().any(|block| matches!(
                &block.kind,
                MarkdownBlockKind::Code { content, .. } if content == expected_code
            )),
            "code block {expected_code:?} missing for {source:?}: {blocks:?}"
        );
        assert!(
            blocks.iter().any(|block| matches!(
                &block.kind,
                MarkdownBlockKind::Paragraph { inlines } if text(inlines) == expected_raw
            )),
            "raw text {expected_raw:?} missing for {source:?}: {blocks:?}"
        );
    }
}

/// Quoted attribute values are opaque tag text: a `</details>` or `<details>`
/// inside another element's attribute neither closes nor nests the region.
#[test]
fn details_attributes_cannot_close_or_open_nested_regions() {
    for (source, expected_body) in [
        (
            "<details><div title=\"</details>\">body</div>tail</details>",
            "<div title=\"</details>\">body</div>tail",
        ),
        (
            "<details><div title=\"<details>\">body</div>tail</details>",
            "<div title=\"<details>\">body</div>tail",
        ),
    ] {
        let document = parse(source);
        assert_arena_integrity(&document);
        assert_eq!(document.root_ids.len(), 1, "root count for {source:?}");
        let MarkdownBlockKind::Details {
            summary,
            child_block_ids,
        } = &root(&document, 0).kind
        else {
            panic!(
                "expected details for {source:?}, got {:?}",
                root(&document, 0).kind
            );
        };
        assert_eq!(text(summary), "", "summary for {source:?}");
        assert_eq!(
            details_body_text(&document, child_block_ids),
            expected_body,
            "body for {source:?}"
        );
    }
}

/// An unclosed `<p>` before a `<summary>` is closed by the summary start tag
/// (HTML "in body" rules), so the summary is still the details' direct child.
/// The same paragraph auto-close applies when other block-level start tags end
/// the paragraph first. A `<p>` outside a button-scope boundary, an unclosed
/// `<div>`, or an unclosed phrasing element still keeps the summary nested.
#[test]
fn details_summary_is_direct_child_after_paragraph_auto_close() {
    for (source, expected_summary, expected_body_fragments) in [
        (
            "<details><p>intro<summary>Real</summary>Body</details>",
            "Real",
            vec!["<p>intro", "Body"],
        ),
        (
            "<details><p>intro<div></div><summary>Real</summary>Body</details>",
            "Real",
            vec!["<p>intro<div></div>", "Body"],
        ),
        (
            "<details><p>intro</p><summary>Real</summary>Body</details>",
            "Real",
            vec!["<p>intro</p>", "Body"],
        ),
        (
            "<details><p>intro<h2>x</h2><summary>Real</summary>Body</details>",
            "Real",
            vec!["<h2>x</h2>", "Body"],
        ),
        (
            "<details><p>intro<span>x</span><summary>Real</summary>Body</details>",
            "Real",
            vec!["<span>x</span>", "Body"],
        ),
        (
            "<details><p><summary>fake</summary><summary>Real</summary>Body</details>",
            "fake",
            vec!["<summary>Real</summary>Body"],
        ),
        // Guard: `<button>` bounds `<p>` button scope, so the summary stays
        // nested in the button/paragraph per HTML parsing.
        (
            "<details><p>intro<button><summary>Real</summary>Body</details>",
            "",
            vec!["<p>intro<button><summary>Real</summary>Body"],
        ),
        // Guard: an unclosed `<div>` contains the next summary.
        (
            "<details><div><p>intro<summary>Real</summary>Body</div></details>",
            "",
            vec!["Body"],
        ),
        // Guard: a phrasing element is not a block-level summary parent.
        (
            "<details><span>intro<summary>Real</summary>Body</details>",
            "",
            vec!["Body"],
        ),
    ] {
        let document = parse(source);
        assert_arena_integrity(&document);
        assert_eq!(document.root_ids.len(), 1, "root count for {source:?}");
        let MarkdownBlockKind::Details {
            summary,
            child_block_ids,
        } = &root(&document, 0).kind
        else {
            panic!(
                "expected details for {source:?}, got {:?}",
                root(&document, 0).kind
            );
        };
        assert_eq!(text(summary), expected_summary, "summary for {source:?}");
        let body = details_body_text(&document, child_block_ids);
        for fragment in expected_body_fragments {
            assert!(
                body.contains(fragment),
                "body for {source:?} must contain {fragment:?}: {body:?}"
            );
        }
    }
}

/// Multi-line opening/summary/closing tags are still one HTML tag, and raw
/// `<details`/`</details` text inside an attribute is not structure.
#[test]
fn details_multiline_tags_and_attribute_text_stay_one_region() {
    for (source, expected_summary, expected_body) in [
        (
            "<details\n open>\n<summary>S</summary>\nBody\n</details>\n",
            "S",
            "Body",
        ),
        (
            "<details\n data-x=\">\">\n<summary>S</summary>Body</details>",
            "S",
            "Body",
        ),
        (
            "<details\n data-x=\"<details>\">\n<summary>S</summary>Body</details>",
            "S",
            "Body",
        ),
        (
            "<details><summary\n data-x=\">\">\nS</summary>Body</details\n>",
            "S",
            "Body",
        ),
        (
            "<details><div title=\"<details>\">body</div>tail</details>",
            "",
            "<div title=\"<details>\">body</div>tail",
        ),
        (
            "<details data-x=\"</details>\"><summary>S</summary>Body</details>",
            "S",
            "Body",
        ),
        (
            "<details><div title='</details>'>body</div>tail</details>",
            "",
            "<div title='</details>'>body</div>tail",
        ),
    ] {
        let document = parse(source);
        assert_arena_integrity(&document);
        assert_eq!(document.root_ids.len(), 1, "root count for {source:?}");
        let MarkdownBlockKind::Details {
            summary,
            child_block_ids,
        } = &root(&document, 0).kind
        else {
            panic!(
                "expected details for {source:?}, got {:?}",
                root(&document, 0).kind
            );
        };
        assert_eq!(text(summary), expected_summary, "summary for {source:?}");
        assert_eq!(
            details_body_text(&document, child_block_ids),
            expected_body,
            "body for {source:?}"
        );
    }
}

#[test]
fn details_after_inline_text_or_container_prefix_stays_in_place() {
    let inline_source = "hello <details><summary>S</summary>body</details>";
    let document = parse(inline_source);
    assert_arena_integrity(&document);
    assert_eq!(
        text(inlines(root(&document, 0))),
        "hello",
        "prose before an inline <details> must be preserved"
    );
    assert_eq!(document.root_ids.len(), 2);
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 1).kind
    else {
        panic!(
            "expected details after the prefix, got {:?}",
            root(&document, 1).kind
        );
    };
    assert_eq!(text(summary), "S");
    let blocks = children(&document, child_block_ids);
    assert_eq!(blocks.len(), 1);
    assert_eq!(text(inlines(blocks[0])), "body");

    let quoted_source = "> <details><summary>S</summary>body</details>";
    let document = parse(quoted_source);
    assert_arena_integrity(&document);
    assert!(
        !document
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
        "quoted <details> must not escape its quote"
    );
    assert_eq!(document.root_ids.len(), 1);
    let MarkdownBlockKind::Quote {
        child_block_ids, ..
    } = &root(&document, 0).kind
    else {
        panic!("expected quote, got {:?}", root(&document, 0).kind);
    };
    let blocks = children(&document, child_block_ids);
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        text(inlines(blocks[0])),
        "<details><summary>S</summary>body</details>"
    );

    let list_source = "- <details><summary>S</summary>body</details>";
    let document = parse(list_source);
    assert_arena_integrity(&document);
    assert!(
        !document
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
        "listed <details> must not escape its list item"
    );
    let MarkdownBlockKind::List { items, .. } = &root(&document, 0).kind else {
        panic!("expected list, got {:?}", root(&document, 0).kind);
    };
    let blocks = children(&document, &items[0].child_block_ids);
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        text(inlines(blocks[0])),
        "<details><summary>S</summary>body</details>"
    );

    let footnote_source = "[^1]: <details><summary>S</summary>body</details>";
    let document = parse(footnote_source);
    assert_arena_integrity(&document);
    assert!(
        !document
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
        "footnote <details> must not escape its definition"
    );
    let MarkdownBlockKind::FootnoteDefinition {
        child_block_ids, ..
    } = &root(&document, 0).kind
    else {
        panic!(
            "expected footnote definition, got {:?}",
            root(&document, 0).kind
        );
    };
    let blocks = children(&document, child_block_ids);
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        text(inlines(blocks[0])),
        "<details><summary>S</summary>body</details>"
    );
}

#[test]
fn list_continuation_details_stays_in_its_item() {
    for source in [
        "- item\n  <details><summary>S</summary>body</details>\n",
        "- item\n\n  <details><summary>S</summary>body</details>\n",
    ] {
        let document = parse(source);
        assert_arena_integrity(&document);
        assert!(
            !document
                .blocks
                .iter()
                .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
            "a list-continuation <details> must stay literal raw HTML: {source:?}"
        );
        assert_eq!(
            document.root_ids.len(),
            1,
            "the list must remain the only root block: {source:?}"
        );
        let MarkdownBlockKind::List { items, .. } = &root(&document, 0).kind else {
            panic!("expected list, got {:?}", root(&document, 0).kind);
        };
        assert_eq!(items.len(), 1, "item count for {source:?}");
        let texts: Vec<String> = children(&document, &items[0].child_block_ids)
            .iter()
            .map(|block| text(inlines(block)))
            .collect();
        assert_eq!(
            texts,
            ["item", "<details><summary>S</summary>body</details>"],
            "list item children for {source:?}"
        );
    }
}

#[test]
fn nested_list_continuation_details_stays_in_its_item() {
    let nested = parse("- outer\n  - inner\n  <details><summary>S</summary>body</details>\n");
    assert_arena_integrity(&nested);
    assert!(
        !nested
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
        "nested-list <details> must stay literal raw HTML"
    );
    assert_eq!(nested.root_ids.len(), 1);
    let MarkdownBlockKind::List {
        items: outer_items, ..
    } = &root(&nested, 0).kind
    else {
        panic!("expected outer list, got {:?}", root(&nested, 0).kind);
    };
    let outer_children = children(&nested, &outer_items[0].child_block_ids);
    assert_eq!(outer_children.len(), 3, "outer item children");
    assert_eq!(text(inlines(outer_children[0])), "outer");
    let MarkdownBlockKind::List {
        items: inner_items, ..
    } = &outer_children[1].kind
    else {
        panic!("expected inner list, got {:?}", outer_children[1].kind);
    };
    let inner_children = children(&nested, &inner_items[0].child_block_ids);
    assert_eq!(inner_children.len(), 1, "inner item children");
    assert_eq!(text(inlines(inner_children[0])), "inner");
    assert_eq!(
        text(inlines(outer_children[2])),
        "<details><summary>S</summary>body</details>"
    );
}

#[test]
fn ordered_list_continuation_details_stays_in_its_item() {
    let ordered = parse("1. item\n   <details><summary>S</summary>body</details>\n");
    assert_arena_integrity(&ordered);
    assert!(
        !ordered
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
        "ordered-list <details> must stay literal raw HTML"
    );
    assert_eq!(ordered.root_ids.len(), 1);
    let MarkdownBlockKind::List {
        ordered: is_ordered,
        start_index,
        items,
    } = &root(&ordered, 0).kind
    else {
        panic!("expected ordered list, got {:?}", root(&ordered, 0).kind);
    };
    assert!(*is_ordered);
    assert_eq!(*start_index, 1);
    let texts: Vec<String> = children(&ordered, &items[0].child_block_ids)
        .iter()
        .map(|block| text(inlines(block)))
        .collect();
    assert_eq!(
        texts,
        ["item", "<details><summary>S</summary>body</details>"]
    );
}

#[test]
fn prose_around_container_nested_details_stays_in_its_item() {
    let source = "- item\n  text <details><summary>S</summary>body</details> tail\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    assert!(
        !document
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
        "container-nested inline <details> must stay literal raw HTML"
    );
    assert_eq!(document.root_ids.len(), 1);
    let MarkdownBlockKind::List { items, .. } = &root(&document, 0).kind else {
        panic!("expected list, got {:?}", root(&document, 0).kind);
    };
    let blocks = children(&document, &items[0].child_block_ids);
    assert_eq!(
        blocks.len(),
        1,
        "the whole line remains in the item paragraph"
    );
    assert_eq!(
        text(inlines(blocks[0])),
        "item\ntext <details><summary>S</summary>body</details> tail"
    );
}

#[test]
fn lazy_continuation_details_stays_in_its_container() {
    // A paragraph continuation line that is under-indented for its list item
    // is still part of that item in CommonMark.
    let lazy_list = parse("- item\nhello <details><summary>S</summary>body</details> tail\n");
    assert_arena_integrity(&lazy_list);
    assert!(
        !lazy_list
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
        "lazy list-continuation <details> must stay literal raw HTML"
    );
    assert_eq!(lazy_list.root_ids.len(), 1);
    let MarkdownBlockKind::List { items, .. } = &root(&lazy_list, 0).kind else {
        panic!("expected list, got {:?}", root(&lazy_list, 0).kind);
    };
    let blocks = children(&lazy_list, &items[0].child_block_ids);
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        text(inlines(blocks[0])),
        "item\nhello <details><summary>S</summary>body</details> tail"
    );

    // A lazy line before an indented continuation must not reset the open
    // container, so the following <details> also stays inside the item.
    let lazy_then_indented =
        parse("- item\nhello\n  <details><summary>S</summary>body</details>\n");
    assert_arena_integrity(&lazy_then_indented);
    assert!(
        !lazy_then_indented
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
        "indented <details> after a lazy line must stay literal raw HTML"
    );
    assert_eq!(lazy_then_indented.root_ids.len(), 1);
    let MarkdownBlockKind::List { items, .. } = &root(&lazy_then_indented, 0).kind else {
        panic!("expected list, got {:?}", root(&lazy_then_indented, 0).kind);
    };
    let texts: Vec<String> = children(&lazy_then_indented, &items[0].child_block_ids)
        .iter()
        .map(|block| text(inlines(block)))
        .collect();
    assert_eq!(
        texts,
        ["item\nhello", "<details><summary>S</summary>body</details>"]
    );

    // Blockquotes continue lazily in the same way.
    let lazy_quote = parse("> item\nhello <details><summary>S</summary>body</details> tail\n");
    assert_arena_integrity(&lazy_quote);
    assert!(
        !lazy_quote
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
        "lazy quote-continuation <details> must stay literal raw HTML"
    );
    assert_eq!(lazy_quote.root_ids.len(), 1);
    let MarkdownBlockKind::Quote {
        child_block_ids, ..
    } = &root(&lazy_quote, 0).kind
    else {
        panic!("expected quote, got {:?}", root(&lazy_quote, 0).kind);
    };
    let blocks = children(&lazy_quote, child_block_ids);
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        text(inlines(blocks[0])),
        "item\nhello <details><summary>S</summary>body</details> tail"
    );

    // A lazy line in a nested list keeps the nested item open.
    let lazy_nested =
        parse("- outer\n  - inner\nhello <details><summary>S</summary>body</details> tail\n");
    assert_arena_integrity(&lazy_nested);
    assert!(
        !lazy_nested
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
        "lazy nested-list <details> must stay literal raw HTML"
    );
    assert_eq!(lazy_nested.root_ids.len(), 1);
    let MarkdownBlockKind::List {
        items: outer_items, ..
    } = &root(&lazy_nested, 0).kind
    else {
        panic!("expected outer list, got {:?}", root(&lazy_nested, 0).kind);
    };
    let outer_children = children(&lazy_nested, &outer_items[0].child_block_ids);
    assert_eq!(text(inlines(outer_children[0])), "outer");
    let MarkdownBlockKind::List {
        items: inner_items, ..
    } = &outer_children[1].kind
    else {
        panic!("expected inner list, got {:?}", outer_children[1].kind);
    };
    let inner_children = children(&lazy_nested, &inner_items[0].child_block_ids);
    assert_eq!(inner_children.len(), 1);
    assert_eq!(
        text(inlines(inner_children[0])),
        "inner\nhello <details><summary>S</summary>body</details> tail"
    );
}

#[test]
fn details_inside_raw_html_prefix_stays_raw_html() {
    let top_level = parse("<div> text <details><summary>S</summary>body</details>\n");
    assert_arena_integrity(&top_level);
    assert!(
        !top_level
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
        "a <details> inside a raw HTML block must stay literal raw HTML"
    );
    assert_eq!(top_level.root_ids.len(), 1);
    assert_eq!(
        text(inlines(root(&top_level, 0))),
        "<div> text <details><summary>S</summary>body</details>"
    );

    let after_lazy_item =
        parse("- item\nhello\n<div> x <details><summary>S</summary>body</details>\n");
    assert_arena_integrity(&after_lazy_item);
    assert!(
        !after_lazy_item
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
        "raw HTML after a lazy line must not gain a Details block"
    );
    assert_eq!(after_lazy_item.root_ids.len(), 2);
    assert_eq!(
        text(inlines(root(&after_lazy_item, 1))),
        "<div> x <details><summary>S</summary>body</details>"
    );
    for block in &after_lazy_item.blocks {
        if let MarkdownBlockKind::Paragraph { inlines } = &block.kind {
            assert!(
                !text(inlines).contains("__smkd_details_"),
                "details placeholder must not leak into raw HTML output"
            );
        }
    }
}

#[test]
fn top_level_inline_details_preserves_surrounding_prose() {
    let document = parse("hello <details><summary>S</summary>body</details> tail\n");
    assert_arena_integrity(&document);
    assert_eq!(text(inlines(root(&document, 0))), "hello");
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 1).kind
    else {
        panic!(
            "expected details after the prefix, got {:?}",
            root(&document, 1).kind
        );
    };
    assert_eq!(text(summary), "S");
    assert_eq!(
        text(inlines(children(&document, child_block_ids)[0])),
        "body"
    );
    assert_eq!(text(inlines(root(&document, 2))), "tail");
}

#[test]
fn details_inside_inline_or_fenced_code_stays_code() {
    // A complete `<details>` region that starts inside an inline code span is
    // literal code text, so it must never be hoisted into a Details block.
    // Single- and multi-backtick spans have to be skipped, and so does a span
    // that opens on the tag's line and closes on a later one.
    for (source, expected_code) in [
        (
            "`a <details><summary>S</summary>body</details> b`",
            "a <details><summary>S</summary>body</details> b",
        ),
        (
            "``a <details><summary>S</summary>body</details> b``",
            "a <details><summary>S</summary>body</details> b",
        ),
        (
            "prefix `a <details><summary>S</summary>body</details> b` suffix",
            "a <details><summary>S</summary>body</details> b",
        ),
        (
            "prefix `` a <details><summary>S</summary>body</details> b `` suffix",
            "a <details><summary>S</summary>body</details> b",
        ),
        (
            "`a <details><summary>S</summary>body</details> b\nc`",
            "a <details><summary>S</summary>body</details> b c",
        ),
    ] {
        let document = parse(source);
        assert_arena_integrity(&document);
        assert_eq!(document.root_ids.len(), 1, "root count for {source:?}");
        assert!(
            !document
                .blocks
                .iter()
                .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
            "<details> inside inline code must stay code: {source:?}"
        );
        let paragraph = root(&document, 0);
        let code = inlines(paragraph)
            .iter()
            .find_map(|span| match &span.kind {
                InlineKind::Code { value } => Some(value.as_str()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected an inline code span for {source:?}"));
        assert_eq!(code, expected_code, "inline code content for {source:?}");
        assert!(
            !text(inlines(paragraph)).contains("__smkd_details_"),
            "details placeholder must not leak into code output: {source:?}"
        );
    }

    // Fenced code keeps the tags verbatim too.
    let fenced = parse("```html\n<details><summary>S</summary>body</details>\n```\n");
    assert_arena_integrity(&fenced);
    let MarkdownBlockKind::Code {
        language, content, ..
    } = &root(&fenced, 0).kind
    else {
        panic!(
            "expected a fenced code block, got {:?}",
            root(&fenced, 0).kind
        );
    };
    assert_eq!(language.as_deref(), Some("html"));
    assert_eq!(content, "<details><summary>S</summary>body</details>\n");
    assert!(
        !fenced
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
        "<details> inside fenced code must stay code"
    );

    // A real `<details>` after a code span still opens a Details block, and the
    // preceding code span stays code.
    let document = parse("`x` <details><summary>S</summary>body</details> tail");
    assert_arena_integrity(&document);
    assert_eq!(document.root_ids.len(), 3);
    assert_eq!(text(inlines(root(&document, 0))), "x");
    assert!(inlines(root(&document, 0))
        .iter()
        .any(|span| matches!(&span.kind, InlineKind::Code { value } if value == "x")));
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 1).kind
    else {
        panic!(
            "expected details after the code span, got {:?}",
            root(&document, 1).kind
        );
    };
    assert_eq!(text(summary), "S");
    assert_eq!(
        text(inlines(children(&document, child_block_ids)[0])),
        "body"
    );
    assert_eq!(text(inlines(root(&document, 2))), "tail");
}

#[test]
fn user_fence_cannot_forge_a_details_placeholder() {
    let source =
        "<details><summary>S</summary>body</details>\n\n```__smkd_details_0__\nUSER\n```\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    assert_eq!(document.root_ids.len(), 2);
    assert_eq!(
        document
            .blocks
            .iter()
            .filter(|block| matches!(block.kind, MarkdownBlockKind::Details { .. }))
            .count(),
        1
    );
    let MarkdownBlockKind::Code {
        language, content, ..
    } = &root(&document, 1).kind
    else {
        panic!(
            "user fence must stay a code block, got {:?}",
            root(&document, 1).kind
        );
    };
    assert_eq!(language.as_deref(), Some("__smkd_details_0__"));
    assert_eq!(content, "USER\n");
}

#[test]
fn details_can_be_disabled() {
    let options = ParseOptions {
        enable_details: false,
        ..ParseOptions::default()
    };
    let document = parse_with("<details><summary>S</summary>body</details>\n", &options);
    assert!(!document
        .blocks
        .iter()
        .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })));
    let joined: String = document
        .blocks
        .iter()
        .map(|block| match &block.kind {
            MarkdownBlockKind::Paragraph { inlines } => text(inlines),
            MarkdownBlockKind::Code { content, .. } => content.clone(),
            _ => String::new(),
        })
        .collect();
    assert!(joined.contains("<details>"));
}

#[test]
fn default_options_match_the_frozen_contract() {
    let options = ParseOptions::default();
    assert!(!options.streaming);
    assert!(options.enable_math);
    assert!(options.enable_tables);
    assert!(options.enable_tasklists);
    assert!(options.enable_alerts);
    assert!(options.enable_details);
    assert!(options.enable_highlight);
    assert_eq!(options.enabled_languages, None);
    assert_eq!(
        options.allowed_link_schemes,
        vec![
            "http".to_string(),
            "https".to_string(),
            "mailto".to_string()
        ]
    );
    assert_eq!(options.max_nesting_depth, 16);
    assert_eq!(options.max_highlight_bytes, 32_768);
}

#[test]
fn text_before_summary_survives() {
    let source = "<details>Intro text <summary>Title</summary>More text</details>";
    let document = parse(source);
    assert_arena_integrity(&document);
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 0).kind
    else {
        panic!("expected details, got {:?}", root(&document, 0).kind);
    };
    let body: String = children(&document, child_block_ids)
        .iter()
        .map(|block| text(inlines(block)))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(text(summary), "Title");
    assert_eq!(body, "Intro text\nMore text");
}

#[test]
fn text_before_an_unclosed_summary_survives() {
    let source = "<details>Intro text <summary>Title\nBody</details>";
    let document = parse(source);
    assert_arena_integrity(&document);
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 0).kind
    else {
        panic!("expected details, got {:?}", root(&document, 0).kind);
    };
    assert_eq!(text(summary), "", "an unclosed <summary> is not a summary");
    let body: String = children(&document, child_block_ids)
        .iter()
        .map(|block| text(inlines(block)))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(body, "Intro text\nTitle\nBody");
}

fn details_body_text(
    document: &stream_markdown_core::MarkdownDocument,
    child_block_ids: &[u32],
) -> String {
    children(document, child_block_ids)
        .iter()
        .map(|block| match &block.kind {
            MarkdownBlockKind::Paragraph { inlines }
            | MarkdownBlockKind::Heading { inlines, .. } => text(inlines),
            MarkdownBlockKind::Code { content, .. } => content.clone(),
            other => panic!("unexpected raw HTML body block: {other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn details_body_starting_with_raw_text_html_is_extracted() {
    for (source, expected_summary, expected_body) in [
        ("<details><pre>code</pre></details>", "", "<pre>code</pre>"),
        (
            "<details><pre><summary>fake</summary></pre><summary>Real</summary>Body</details>",
            "Real",
            "<pre><summary>fake</summary></pre>\nBody",
        ),
        (
            "<details><!-- <summary>fake</summary> --><summary>Real</summary>Body</details>",
            "Real",
            "<!-- <summary>fake</summary> -->\nBody",
        ),
    ] {
        let document = parse(source);
        assert_arena_integrity(&document);
        assert_eq!(document.root_ids.len(), 1, "root count for {source:?}");
        let MarkdownBlockKind::Details {
            summary,
            child_block_ids,
        } = &root(&document, 0).kind
        else {
            panic!(
                "expected details for {source:?}, got {:?}",
                root(&document, 0).kind
            );
        };
        assert_eq!(text(summary), expected_summary, "summary for {source:?}");
        assert_eq!(
            details_body_text(&document, child_block_ids),
            expected_body,
            "body for {source:?}"
        );
    }
}

#[test]
fn details_quoted_attribute_gt_is_not_body_text() {
    let source = "<details data-note=\"a>b\"><summary>Title</summary>Body</details>";
    let document = parse(source);
    assert_arena_integrity(&document);
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 0).kind
    else {
        panic!("expected details, got {:?}", root(&document, 0).kind);
    };
    assert_eq!(text(summary), "Title");
    assert_eq!(details_body_text(&document, child_block_ids), "Body");

    let nested = "<details><summary>Outer</summary><details data-note=\"a>b\"><summary>Inner</summary>X</details></details>";
    let document = parse(nested);
    assert_arena_integrity(&document);
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 0).kind
    else {
        panic!("expected outer details, got {:?}", root(&document, 0).kind);
    };
    assert_eq!(text(summary), "Outer");
    let children = children(&document, child_block_ids);
    assert_eq!(
        children.len(),
        1,
        "nested details must be the only body block"
    );
    let MarkdownBlockKind::Details {
        summary: inner_summary,
        child_block_ids: inner_children,
    } = &children[0].kind
    else {
        panic!("expected nested details, got {:?}", children[0].kind);
    };
    assert_eq!(text(inner_summary), "Inner");
    assert_eq!(details_body_text(&document, inner_children), "X");
}

#[test]
fn summary_tag_inside_raw_html_attribute_is_not_structure() {
    let source = "<details><div data-x=\"<summary>fake</summary>\">Body</div></details>";
    let document = parse(source);
    assert_arena_integrity(&document);
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 0).kind
    else {
        panic!("expected details, got {:?}", root(&document, 0).kind);
    };
    assert_eq!(
        text(summary),
        "",
        "a <summary> inside another tag's attribute is raw HTML, not structure"
    );
    assert_eq!(
        details_body_text(&document, child_block_ids),
        "<div data-x=\"<summary>fake</summary>\">Body</div>"
    );

    // A summary nested inside another raw HTML element is not the disclosure
    // label either; the element and its text stay in the body.
    let nested = "<details><div><summary>fake</summary></div>Body</details>";
    let document = parse(nested);
    assert_arena_integrity(&document);
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 0).kind
    else {
        panic!("expected details, got {:?}", root(&document, 0).kind);
    };
    assert_eq!(text(summary), "");
    assert_eq!(
        details_body_text(&document, child_block_ids),
        "<div><summary>fake</summary></div>Body"
    );
}

#[test]
fn stray_backticks_in_separate_paragraphs_do_not_hide_details() {
    // A single literal backtick in one paragraph must not pair with a literal
    // backtick in a later paragraph and make the `<details>` block between them
    // look like inline code. CommonMark code spans never cross a blank line.
    let source = "a ` b\n\n<details><summary>S</summary>Body</details>\n\nc ` d\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    assert_eq!(
        document.root_ids.len(),
        3,
        "expected paragraph + details + paragraph, got {:?}",
        roots(&document)
            .iter()
            .map(|block| &block.kind)
            .collect::<Vec<_>>()
    );
    let first = root(&document, 0);
    assert!(
        matches!(first.kind, MarkdownBlockKind::Paragraph { .. }),
        "first root: {:?}",
        first.kind
    );
    assert_eq!(text(inlines(first)), "a ` b");
    assert!(
        !inlines(first)
            .iter()
            .any(|span| matches!(span.kind, InlineKind::Code { .. })),
        "a lone backtick in its own paragraph is literal text: {:?}",
        inlines(first)
    );
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 1).kind
    else {
        panic!(
            "stray backticks in other paragraphs must not hide the details block, got {:?}",
            root(&document, 1).kind
        );
    };
    assert_eq!(text(summary), "S");
    let body = children(&document, child_block_ids);
    assert_eq!(body.len(), 1, "details body blocks: {body:?}");
    assert_eq!(text(inlines(body[0])), "Body");
    let last = root(&document, 2);
    assert_eq!(text(inlines(last)), "c ` d");
    assert!(
        !inlines(last)
            .iter()
            .any(|span| matches!(span.kind, InlineKind::Code { .. })),
        "the trailing lone backtick is literal text: {:?}",
        inlines(last)
    );
}

#[test]
fn stray_backtick_before_a_details_block_does_not_pair_across_the_block_boundary() {
    // No blank line separates the three lines, but a line that starts with a
    // block-level `<details>` tag is an HTML block and interrupts the
    // paragraph. The literal backtick on line 1 therefore cannot pair with the
    // literal backtick on line 3, and the details block in between is real
    // structure. A blank-line-only window would pair them and emit raw HTML.
    let source = "a ` b\n<details><summary>S</summary>Body</details>\nclosing `\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    assert_eq!(
        document.root_ids.len(),
        3,
        "expected paragraph + details + paragraph, got {:?}",
        roots(&document)
            .iter()
            .map(|block| &block.kind)
            .collect::<Vec<_>>()
    );
    assert_eq!(text(inlines(root(&document, 0))), "a ` b");
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&document, 1).kind
    else {
        panic!(
            "details after a paragraph with a literal backtick must be extracted, got {:?}",
            root(&document, 1).kind
        );
    };
    assert_eq!(text(summary), "S");
    let body = children(&document, child_block_ids);
    assert_eq!(body.len(), 1, "details body blocks: {body:?}");
    assert_eq!(text(inlines(body[0])), "Body");
    assert_eq!(text(inlines(root(&document, 2))), "closing `");
}

#[test]
fn details_tag_on_a_middle_line_of_a_multiline_code_span_stays_code() {
    // A code span may span newlines inside one paragraph. A `<details>` tag on
    // a middle line of the span (a line with no backticks of its own) is still
    // literal code text and must not be hoisted into a details block.
    let source = "a `code\nsee <details><summary>S</summary>Body</details> here\nmore` end\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    assert_eq!(
        document.root_ids.len(),
        1,
        "one paragraph, got {:?}",
        roots(&document)
            .iter()
            .map(|block| &block.kind)
            .collect::<Vec<_>>()
    );
    let paragraph = root(&document, 0);
    assert!(
        matches!(paragraph.kind, MarkdownBlockKind::Paragraph { .. }),
        "got {:?}",
        paragraph.kind
    );
    assert!(
        !document
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })),
        "<details> inside a multi-line code span must stay code"
    );
    let spans = inlines(paragraph);
    assert!(
        spans.iter().any(|span| matches!(
            &span.kind,
            InlineKind::Code { value }
                if value == "code see <details><summary>S</summary>Body</details> here more"
        )),
        "the multi-line code span must stay intact: {spans:?}"
    );
    assert!(!text(spans).contains("__smkd_details_"));
}
