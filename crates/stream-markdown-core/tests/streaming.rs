//! Streaming behaviour: `is_closed` transitions, nesting flattening, stable ids.

mod common;

use common::*;
use stream_markdown_core::{MarkdownBlockKind, ParseOptions};

fn ids(document: &stream_markdown_core::MarkdownDocument) -> Vec<u64> {
    document
        .blocks
        .iter()
        .map(|block| block.stable_id)
        .collect()
}

/// Ids of the blocks an append can still rewrite: the last root plus the tail of
/// its container chain (the open paragraph/fence/table being streamed into).
fn in_flight_ids(
    document: &stream_markdown_core::MarkdownDocument,
) -> std::collections::HashSet<u64> {
    use stream_markdown_core::MarkdownBlockKind;

    fn last_child(block: &stream_markdown_core::MarkdownBlock) -> Option<u32> {
        match &block.kind {
            MarkdownBlockKind::Quote {
                child_block_ids, ..
            }
            | MarkdownBlockKind::Details {
                child_block_ids, ..
            }
            | MarkdownBlockKind::FootnoteDefinition {
                child_block_ids, ..
            } => child_block_ids.last().copied(),
            MarkdownBlockKind::List { items, .. } => items
                .last()
                .and_then(|item| item.child_block_ids.last().copied()),
            _ => None,
        }
    }

    let mut ids = std::collections::HashSet::new();
    let mut cursor = document.root_ids.last().copied();
    while let Some(id) = cursor {
        let block = &document.blocks[id as usize];
        ids.insert(block.stable_id);
        cursor = last_child(block);
    }
    ids
}

fn code_state(document: &stream_markdown_core::MarkdownDocument) -> (bool, String) {
    for block in &document.blocks {
        if let MarkdownBlockKind::Code {
            content, is_closed, ..
        } = &block.kind
        {
            return (*is_closed, content.clone());
        }
    }
    panic!("no code block in document");
}

#[test]
fn open_fence_is_marked_not_closed_only_while_streaming() {
    let source = "```rust\nfn main() {\n    println!(\"hi\");\n";
    let streamed = streaming(source);
    assert_arena_integrity(&streamed);
    let (is_closed, content) = code_state(&streamed);
    assert!(!is_closed);
    assert_eq!(content, "fn main() {\n    println!(\"hi\");\n");

    let settled = parse(source);
    let (is_closed, _) = code_state(&settled);
    assert!(is_closed);
}

#[test]
fn closed_fence_is_closed_while_streaming() {
    let streamed = streaming("```rust\nfn main() {}\n```\n");
    let (is_closed, content) = code_state(&streamed);
    assert!(is_closed);
    assert_eq!(content, "fn main() {}\n");
}

#[test]
fn streaming_open_fence_with_blank_lines_terminates_and_keeps_content() {
    // Regression for the trailing-open-fence streaming path: blank content lines
    // inside the fence must not stall the source scanner.
    let cases = [
        ("```\na\n\n", "a\n\n"),
        ("```\n\na\n", "\na\n"),
        ("```\n\n\n", "\n\n"),
        ("```\n", ""),
        ("~~~\n\n", "\n"),
    ];
    for (source, expected) in cases {
        let document = streaming(source);
        assert_arena_integrity(&document);
        assert_eq!(document.root_ids.len(), 1, "single fence for {source:?}");
        match &root(&document, 0).kind {
            MarkdownBlockKind::Code {
                content, is_closed, ..
            } => {
                assert_eq!(content, expected, "content for {source:?}");
                assert!(!is_closed, "trailing open fence for {source:?}");
            }
            other => panic!("expected code block, got {other:?}"),
        }
    }
}

#[test]
fn tilde_fences_and_four_backtick_fences_track_closure() {
    let streamed = streaming("~~~sh\necho hi\n");
    let (is_closed, content) = code_state(&streamed);
    assert!(!is_closed);
    assert_eq!(content, "echo hi\n");

    let streamed = streaming("````md\n```\nnested\n```\n````\n");
    let (is_closed, content) = code_state(&streamed);
    assert!(is_closed);
    assert_eq!(content, "```\nnested\n```\n");
}

#[test]
fn deep_quote_nesting_flattens_at_the_cap() {
    let source = format!("{}deep quote\n", "> ".repeat(500));
    let document = streaming(&source);
    assert_arena_integrity(&document);
    let quotes = document
        .blocks
        .iter()
        .filter(|block| matches!(block.kind, MarkdownBlockKind::Quote { .. }))
        .count();
    assert_eq!(
        quotes,
        usize::from(ParseOptions::default().max_nesting_depth)
    );
    // Walk down the quote chain and find the flattened paragraph.
    let mut cursor = document.root_ids.clone();
    let mut depth = 0;
    while let Some(id) = cursor.first().copied() {
        match &document.blocks[id as usize].kind {
            MarkdownBlockKind::Quote {
                child_block_ids, ..
            } => {
                depth += 1;
                cursor = child_block_ids.clone();
            }
            MarkdownBlockKind::Paragraph { inlines } => {
                assert_eq!(text(inlines), "deep quote");
                assert_eq!(depth, 16);
                break;
            }
            other => panic!("unexpected block in flattened chain: {other:?}"),
        }
    }
}

#[test]
fn deep_list_nesting_flattens_without_recursion() {
    let mut source = String::new();
    for depth in 0..500 {
        source.push_str(&"  ".repeat(depth));
        source.push_str("- item\n");
    }
    let document = streaming(&source);
    assert_arena_integrity(&document);
    assert!(!document.blocks.is_empty());
}

#[test]
fn zero_nesting_cap_flattens_everything() {
    let options = ParseOptions {
        max_nesting_depth: 0,
        ..ParseOptions::default()
    };
    let document = parse_with("> quoted\n\n- one\n- two\n", &options);
    assert_arena_integrity(&document);
    assert!(!document
        .blocks
        .iter()
        .any(|block| matches!(block.kind, MarkdownBlockKind::Quote { .. })));
    assert!(!document
        .blocks
        .iter()
        .any(|block| matches!(block.kind, MarkdownBlockKind::List { .. })));
    let texts: Vec<String> = document
        .blocks
        .iter()
        .filter_map(|block| match &block.kind {
            MarkdownBlockKind::Paragraph { inlines } => Some(text(inlines)),
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec!["quoted", "one", "two"]);
}

#[test]
fn duplicated_blocks_get_unique_stable_ids() {
    let source =
        "---\n\n---\n\n---\n\nsame paragraph\n\nsame paragraph\n\n```\nx\n```\n\n```\nx\n```\n";
    let document = parse(source);
    assert_arena_integrity(&document);
    assert_eq!(document.blocks.len(), 7);
    assert_eq!(ids(&document).len(), 7);
}

#[test]
fn ids_survive_streaming_appends_at_ten_byte_steps() {
    let source = "# Title\n\n```rust\nfn main() {}\n```\n\nParagraph with **bold** and `code`.\n\n---\n\n> quote\n\n- item\n\n| a | b |\n| - | - |\n| 1 | 2 |\n";
    assert!(source.is_ascii(), "test steps rely on ASCII byte offsets");
    let mut previous: Vec<u64> = Vec::new();
    let mut previous_in_flight: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut step = 10;
    while step <= source.len() {
        let document = streaming(&source[..step]);
        assert_arena_integrity(&document);
        let current = ids(&document);
        let in_flight = in_flight_ids(&document);
        // Everything the append cannot touch any more must keep its id.
        for id in &previous {
            if !previous_in_flight.contains(id) {
                assert!(
                    current.contains(id),
                    "stable id {id} disappeared at step {step}"
                );
            }
        }
        previous = current;
        previous_in_flight = in_flight;
        step += 10;
    }
    let final_streamed = streaming(source);
    let final_plain = parse(source);
    assert_eq!(ids(&final_streamed), ids(&final_plain));
}

#[test]
fn appending_after_a_closed_block_keeps_earlier_ids() {
    let prefix = "# Title\n\n```rust\nfn main() {}\n```\n";
    let first = streaming(prefix);
    let extended = streaming(&format!("{prefix}\nmore text\n\n---\n"));
    for id in ids(&first) {
        assert!(
            ids(&extended).contains(&id),
            "id {id} changed when appending to the tail"
        );
    }
}

#[test]
fn code_block_id_is_stable_between_streaming_and_settled_parses() {
    let source = "```rust\nfn main() {}\n```\n";
    assert_eq!(ids(&streaming(source)), ids(&parse(source)));
}

#[test]
fn closed_code_blocks_hit_the_highlight_cache_every_streaming_step() {
    // Requires at least one lexer; without a lexer no span lookup happens.
    #[cfg(feature = "lang-rust")]
    {
        use stream_markdown_core::{LanguageRegistry, StreamMarkdownEngine};

        let engine = StreamMarkdownEngine::new(LanguageRegistry::with_enabled_features());
        let prefix = "```rust\nfn main() {}\n```\n\n";
        let options = ParseOptions {
            streaming: true,
            ..ParseOptions::default()
        };
        let mut hits_after_first = 0;
        for step in 0..200 {
            let text = format!("{prefix}{}", "x".repeat(step));
            let document = engine.parse_markdown(&text, &options);
            let code = document
                .blocks
                .iter()
                .find(|block| matches!(block.kind, MarkdownBlockKind::Code { .. }))
                .expect("code block");
            if let MarkdownBlockKind::Code { spans, .. } = &code.kind {
                assert!(!spans.is_empty(), "lexer must produce spans at step {step}");
            }
            if step > 0 {
                hits_after_first += 1;
            }
        }
        let stats = engine.cache_stats();
        assert_eq!(stats.misses, 1, "only the first lookup may miss");
        assert_eq!(stats.hits, hits_after_first);
    }
}

#[test]
fn nested_trailing_open_fence_is_marked_not_closed_only_while_streaming() {
    fn assert_nested_code(
        document: &stream_markdown_core::MarkdownDocument,
        quoted: bool,
        source: &str,
    ) {
        let root_block = root(document, 0);
        match (quoted, &root_block.kind) {
            (
                true,
                MarkdownBlockKind::Quote {
                    child_block_ids, ..
                },
            ) => assert!(
                children(document, child_block_ids)
                    .iter()
                    .any(|block| matches!(block.kind, MarkdownBlockKind::Code { .. })),
                "code must stay inside its quote for {source:?}"
            ),
            (false, MarkdownBlockKind::List { items, .. }) => assert!(
                items
                    .iter()
                    .any(|item| children(document, &item.child_block_ids)
                        .iter()
                        .any(|block| matches!(block.kind, MarkdownBlockKind::Code { .. }))),
                "code must stay inside its list item for {source:?}"
            ),
            _ => panic!("unexpected container for {source:?}: {:?}", root_block.kind),
        }
    }

    for (source, quoted) in [
        ("> ~~~\n> code", true),
        ("- ~~~\n  code", false),
        ("> ```\n> code", true),
    ] {
        let streamed = streaming(source);
        assert_arena_integrity(&streamed);
        assert_nested_code(&streamed, quoted, source);
        let (is_closed, content) = code_state(&streamed);
        assert_eq!(content, "code", "content for {source:?}");
        assert!(!is_closed, "nested open fence must be open for {source:?}");

        assert!(parse(source).blocks.iter().any(|block| matches!(
            block.kind,
            MarkdownBlockKind::Code {
                is_closed: true,
                ..
            }
        )));
    }

    for (source, quoted) in [
        ("> ~~~\n> code\n> ~~~\n", true),
        ("- ~~~\n  code\n  ~~~\n", false),
        ("> ```\n> code\n> ```\n", true),
    ] {
        let document = streaming(source);
        assert_nested_code(&document, quoted, source);
        let (is_closed, _) = code_state(&document);
        assert!(
            is_closed,
            "closed nested fence must be closed for {source:?}"
        );
    }

    // An indented code block is not a fenced code block, so it has no
    // unterminated fence to mark open.
    let (is_closed, _) = code_state(&streaming("    code\n"));
    assert!(is_closed, "indented code must stay closed");
}

#[test]
fn raw_html_block_does_not_mark_an_earlier_closed_code_block_open() {
    let source = "```\nclosed\n```\n<div>\n~~~\n\\(x\\)\n";
    let document = streaming(source);
    assert_arena_integrity(&document);
    let (is_closed, content) = code_state(&document);
    assert_eq!(content, "closed\n");
    assert!(
        is_closed,
        "a closed code block before and unrelated to raw HTML must stay closed"
    );
}

#[test]
fn deeply_nested_markdown_does_not_overflow_the_builder() {
    // Adversarial combination: nesting, code, math and tables in one stream.
    let mut source = String::new();
    for _ in 0..200 {
        source.push_str("> ");
    }
    source.push_str("deep\n\n");
    for _ in 0..50 {
        source.push_str("- [x] item\n");
    }
    let document = streaming(&source);
    assert_arena_integrity(&document);
    assert!(document.blocks.len() >= 16);
}

#[test]
fn open_fence_body_backtick_after_a_stray_backtick_keeps_the_fence_open() {
    // A literal backtick in an earlier paragraph must not pair with a backtick
    // inside an open fenced code block: the document-wide pairing used to jump
    // over the fence opener, so the still-open fence was reported as closed.
    let source =
        "a ` b\n\n```rust\nlet x = `; // open fence with a single backtick on first code line\n";
    let streamed = streaming(source);
    assert_arena_integrity(&streamed);
    assert_eq!(streamed.root_ids.len(), 2, "paragraph + code block");
    let paragraph = root(&streamed, 0);
    assert!(
        matches!(paragraph.kind, MarkdownBlockKind::Paragraph { .. }),
        "first root: {:?}",
        paragraph.kind
    );
    assert_eq!(text(inlines(paragraph)), "a ` b");
    let (is_closed, content) = code_state(&streamed);
    assert_eq!(
        content,
        "let x = `; // open fence with a single backtick on first code line\n"
    );
    assert!(
        !is_closed,
        "an open fence whose body contains a single backtick must stay unclosed"
    );
}

#[test]
fn details_survive_streaming_frames_when_a_later_paragraph_has_a_stray_backtick() {
    // The same prefix has a details block while streaming; appending a later
    // paragraph with a literal backtick must not flip the block structure back
    // to raw HTML paragraphs.
    let source = "a ` b\n\n<details><summary>S</summary>Body</details>\n\nc ` d\n";
    let prefix_end = source.find("c `").expect("closing paragraph") - 2;
    let prefix = streaming(&source[..prefix_end]);
    assert_arena_integrity(&prefix);
    assert_eq!(prefix.root_ids.len(), 2, "paragraph + details in prefix");
    assert!(
        matches!(root(&prefix, 1).kind, MarkdownBlockKind::Details { .. }),
        "the details block must be settled before the closing paragraph arrives: {:?}",
        root(&prefix, 1).kind
    );

    let full = streaming(source);
    assert_arena_integrity(&full);
    assert_eq!(
        full.root_ids.len(),
        3,
        "adding the stray backtick later must not change earlier block structure"
    );
    let MarkdownBlockKind::Details {
        summary,
        child_block_ids,
    } = &root(&full, 1).kind
    else {
        panic!(
            "details block flipped back after a later stray backtick: {:?}",
            root(&full, 1).kind
        );
    };
    assert_eq!(text(summary), "S");
    let body = children(&full, child_block_ids);
    assert_eq!(text(inlines(body[0])), "Body");
    assert_eq!(text(inlines(root(&full, 2))), "c ` d");
}
