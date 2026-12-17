//! Shared helpers for the StreamMarkdown kernel integration tests.
//!
//! Each integration test binary compiles this module separately, so unused
//! helpers are expected and allowed.
#![allow(dead_code)]

use stream_markdown_core::{
    HighlightSpan, InlineKind, InlineSpan, LanguageRegistry, MarkdownBlock, MarkdownBlockKind,
    MarkdownDocument, ParseOptions, StreamMarkdownEngine,
};

/// Engine with an empty registry: parsing never needs a grammar.
pub fn engine() -> StreamMarkdownEngine {
    StreamMarkdownEngine::new(LanguageRegistry::new())
}

/// Parse with the default options.
pub fn parse(text: &str) -> MarkdownDocument {
    engine().parse_markdown(text, &ParseOptions::default())
}

/// Parse with custom options.
pub fn parse_with(text: &str, options: &ParseOptions) -> MarkdownDocument {
    engine().parse_markdown(text, options)
}

/// Parse in streaming mode.
pub fn streaming(text: &str) -> MarkdownDocument {
    parse_with(
        text,
        &ParseOptions {
            streaming: true,
            ..ParseOptions::default()
        },
    )
}

/// Resolve one block by arena id.
pub fn block(document: &MarkdownDocument, id: u32) -> &MarkdownBlock {
    &document.blocks[id as usize]
}

/// Root blocks in document order.
pub fn roots(document: &MarkdownDocument) -> Vec<&MarkdownBlock> {
    document
        .root_ids
        .iter()
        .map(|id| block(document, *id))
        .collect()
}

/// The `index`-th root block.
pub fn root(document: &MarkdownDocument, index: usize) -> &MarkdownBlock {
    &document.blocks[document.root_ids[index] as usize]
}

/// Child blocks of a container, resolved in order.
pub fn children<'a>(document: &'a MarkdownDocument, ids: &[u32]) -> Vec<&'a MarkdownBlock> {
    ids.iter().map(|id| block(document, *id)).collect()
}

/// Flatten inline spans to plain text; soft/hard breaks become newlines.
pub fn text(inlines: &[InlineSpan]) -> String {
    let mut output = String::new();
    for span in inlines {
        match &span.kind {
            InlineKind::Text { value } | InlineKind::Code { value } => output.push_str(value),
            InlineKind::Math { latex } => output.push_str(latex),
            InlineKind::Image { alt, .. } => output.push_str(alt),
            InlineKind::FootnoteRef { label } => {
                output.push_str("[^");
                output.push_str(label);
                output.push(']');
            }
            InlineKind::SoftBreak | InlineKind::HardBreak => output.push('\n'),
        }
    }
    output
}

/// Inlines of a paragraph or heading block.
pub fn inlines(block: &MarkdownBlock) -> &[InlineSpan] {
    match &block.kind {
        MarkdownBlockKind::Paragraph { inlines } | MarkdownBlockKind::Heading { inlines, .. } => {
            inlines
        }
        other => panic!("block is not inline-bearing: {other:?}"),
    }
}

/// Assert every arena reference resolves and ids are unique.
pub fn assert_arena_integrity(document: &MarkdownDocument) {
    let len = u32::try_from(document.blocks.len()).expect("arena size");
    let mut ids = std::collections::HashSet::new();
    for block in &document.blocks {
        assert!(
            ids.insert(block.stable_id),
            "duplicate stable_id {}",
            block.stable_id
        );
    }
    for id in &document.root_ids {
        assert!(*id < len, "root id {id} out of range");
    }
    for block in &document.blocks {
        let referenced: &[u32] = match &block.kind {
            MarkdownBlockKind::Quote {
                child_block_ids, ..
            }
            | MarkdownBlockKind::Details {
                child_block_ids, ..
            }
            | MarkdownBlockKind::FootnoteDefinition {
                child_block_ids, ..
            } => child_block_ids,
            _ => &[],
        };
        for id in referenced {
            assert!(*id < len, "child id {id} out of range");
        }
        if let MarkdownBlockKind::List { items, .. } = &block.kind {
            for item in items {
                for id in &item.child_block_ids {
                    assert!(*id < len, "item child id {id} out of range");
                }
            }
        }
    }
}

/// Assert every highlight span is a valid, ordered UTF-8 slice range.
pub fn assert_spans_valid(code: &str, spans: &[HighlightSpan]) {
    let mut previous_end = 0u32;
    for span in spans {
        assert!(span.start < span.end, "empty span: {span:?}");
        assert!(span.end as usize <= code.len(), "span past end: {span:?}");
        assert!(
            code.is_char_boundary(span.start as usize),
            "start not on a char boundary: {span:?}"
        );
        assert!(
            code.is_char_boundary(span.end as usize),
            "end not on a char boundary: {span:?}"
        );
        assert!(
            span.start >= previous_end,
            "overlapping spans: {span:?} after end {previous_end}"
        );
        previous_end = span.end;
    }
}
