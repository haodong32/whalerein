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
    assert!(blocks
        .iter()
        .any(|block| matches!(block.kind, MarkdownBlockKind::Details { .. })));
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
