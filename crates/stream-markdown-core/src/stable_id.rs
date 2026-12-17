//! Document-unique, streaming-stable block identifiers.
//!
//! `stable_id = hash(kind_tag, content_hash, occurrence_index)`. The occurrence
//! index counts earlier blocks of the same `(kind_tag, content_hash)` pair, so
//! duplicated blocks (repeated rules, repeated paragraphs) stay distinct while
//! IDs of already-emitted blocks never change when a stream appends to the tail.
//!
//! Container content hashes deliberately exclude the mutable tail of the
//! document (child ids, list item counts, table body rows, `is_closed`): an
//! append that only extends the final container must not rename earlier blocks.

use std::collections::{HashMap, HashSet};

use xxhash_rust::xxh3::xxh3_64;

use crate::ir::{AlertKind, InlineKind, InlineSpan, MarkdownBlockKind, TableAlignment};

const TAG_PARAGRAPH: u8 = 1;
const TAG_HEADING: u8 = 2;
const TAG_LIST: u8 = 3;
const TAG_QUOTE: u8 = 4;
const TAG_RULE: u8 = 5;
const TAG_CODE: u8 = 6;
const TAG_TABLE: u8 = 7;
const TAG_MATH_BLOCK: u8 = 8;
const TAG_DETAILS: u8 = 9;
const TAG_FOOTNOTE_DEFINITION: u8 = 10;

/// Stable structural tag for one block kind; also the first hash input.
pub(crate) fn kind_tag(kind: &MarkdownBlockKind) -> u8 {
    match kind {
        MarkdownBlockKind::Paragraph { .. } => TAG_PARAGRAPH,
        MarkdownBlockKind::Heading { .. } => TAG_HEADING,
        MarkdownBlockKind::List { .. } => TAG_LIST,
        MarkdownBlockKind::Quote { .. } => TAG_QUOTE,
        MarkdownBlockKind::Rule => TAG_RULE,
        MarkdownBlockKind::Code { .. } => TAG_CODE,
        MarkdownBlockKind::Table { .. } => TAG_TABLE,
        MarkdownBlockKind::MathBlock { .. } => TAG_MATH_BLOCK,
        MarkdownBlockKind::Details { .. } => TAG_DETAILS,
        MarkdownBlockKind::FootnoteDefinition { .. } => TAG_FOOTNOTE_DEFINITION,
    }
}

fn inline_tag(kind: &InlineKind) -> u8 {
    match kind {
        InlineKind::Text { .. } => 1,
        InlineKind::SoftBreak => 2,
        InlineKind::HardBreak => 3,
        InlineKind::Code { .. } => 4,
        InlineKind::Math { .. } => 5,
        InlineKind::Image { .. } => 6,
        InlineKind::FootnoteRef { .. } => 7,
    }
}

fn alert_tag(alert: AlertKind) -> u8 {
    match alert {
        AlertKind::Note => 1,
        AlertKind::Tip => 2,
        AlertKind::Important => 3,
        AlertKind::Warning => 4,
        AlertKind::Caution => 5,
    }
}

fn alignment_tag(alignment: TableAlignment) -> u8 {
    match alignment {
        TableAlignment::None => 0,
        TableAlignment::Left => 1,
        TableAlignment::Center => 2,
        TableAlignment::Right => 3,
    }
}

/// Append-only byte encoder handed to a single `xxh3_64` call.
struct Encoder {
    bytes: Vec<u8>,
}

impl Encoder {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(64),
        }
    }

    fn u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    fn u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn bool(&mut self, value: bool) {
        self.u8(u8::from(value));
    }

    fn bytes(&mut self, value: &[u8]) {
        self.u32(u32::try_from(value.len()).unwrap_or(u32::MAX));
        self.bytes.extend_from_slice(value);
    }

    fn str(&mut self, value: &str) {
        self.bytes(value.as_bytes());
    }

    fn opt_str(&mut self, value: Option<&str>) {
        match value {
            Some(value) => {
                self.u8(1);
                self.str(value);
            }
            None => self.u8(0),
        }
    }

    fn style(&mut self, style: crate::ir::InlineStyle) {
        self.u8(u8::from(style.bold)
            | (u8::from(style.italic) << 1)
            | (u8::from(style.strikethrough) << 2));
    }

    fn inline(&mut self, span: &InlineSpan) {
        self.u8(inline_tag(&span.kind));
        match &span.kind {
            InlineKind::Text { value }
            | InlineKind::Code { value }
            | InlineKind::Math { latex: value } => self.str(value),
            InlineKind::Image { alt, url } => {
                self.str(alt);
                self.str(url);
            }
            InlineKind::FootnoteRef { label } => self.str(label),
            InlineKind::SoftBreak | InlineKind::HardBreak => {}
        }
        self.style(span.style);
        match &span.link {
            Some(link) => {
                self.u8(1);
                self.str(&link.url);
                self.bool(link.allowed);
            }
            None => self.u8(0),
        }
    }

    fn inlines(&mut self, spans: &[InlineSpan]) {
        self.u32(u32::try_from(spans.len()).unwrap_or(u32::MAX));
        for span in spans {
            self.inline(span);
        }
    }

    fn finish(self) -> u64 {
        xxh3_64(&self.bytes)
    }
}

/// Hash of the stable part of a block's content (see the module docs for what
/// is intentionally excluded).
pub(crate) fn content_hash(kind: &MarkdownBlockKind) -> u64 {
    let mut encoder = Encoder::new();
    match kind {
        MarkdownBlockKind::Paragraph { inlines } => encoder.inlines(inlines),
        MarkdownBlockKind::Heading { level, inlines } => {
            encoder.u8(*level);
            encoder.inlines(inlines);
        }
        MarkdownBlockKind::List {
            ordered,
            start_index,
            ..
        } => {
            encoder.bool(*ordered);
            encoder.u32(*start_index);
        }
        MarkdownBlockKind::Quote { alert, .. } => match alert {
            Some(alert) => {
                encoder.u8(1);
                encoder.u8(alert_tag(*alert));
            }
            None => encoder.u8(0),
        },
        MarkdownBlockKind::Rule => {}
        MarkdownBlockKind::Code {
            language, content, ..
        } => {
            encoder.opt_str(language.as_deref());
            encoder.str(content);
        }
        MarkdownBlockKind::Table {
            alignments,
            headers,
            ..
        } => {
            encoder.u32(u32::try_from(alignments.len()).unwrap_or(u32::MAX));
            for alignment in alignments {
                encoder.u8(alignment_tag(*alignment));
            }
            for cell in headers {
                encoder.inlines(cell);
            }
        }
        MarkdownBlockKind::MathBlock { latex, .. } => encoder.str(latex),
        MarkdownBlockKind::Details { summary, .. } => encoder.inlines(summary),
        MarkdownBlockKind::FootnoteDefinition { label, .. } => encoder.str(label),
    }
    encoder.finish()
}

/// Allocates stream-stable, document-unique ids in emit order.
#[derive(Debug, Default)]
pub(crate) struct StableIdAllocator {
    occurrences: HashMap<(u8, u64), u32>,
    used: HashSet<u64>,
}

impl StableIdAllocator {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Allocate the identifier for one block.
    pub(crate) fn allocate(&mut self, kind: &MarkdownBlockKind) -> u64 {
        let tag = kind_tag(kind);
        let content = content_hash(kind);
        let key = (tag, content);
        let mut occurrence = self.occurrences.get(&key).copied().unwrap_or(0);
        loop {
            let id = combine(tag, content, occurrence);
            if self.used.insert(id) {
                self.occurrences.insert(key, occurrence.saturating_add(1));
                return id;
            }
            // A 64-bit collision. Nudge the occurrence counter until the
            // identifier is unique; determinism is preserved because the same
            // document always probes in the same order.
            occurrence = occurrence.saturating_add(1);
        }
    }
}

/// Mix the three inputs into one 64-bit identifier.
fn combine(tag: u8, content: u64, occurrence: u32) -> u64 {
    let mut bytes = [0u8; 13];
    bytes[0] = tag;
    bytes[1..9].copy_from_slice(&content.to_le_bytes());
    bytes[9..13].copy_from_slice(&occurrence.to_le_bytes());
    xxh3_64(&bytes)
}

#[cfg(test)]
mod tests {
    use super::{combine, content_hash, kind_tag, StableIdAllocator};
    use crate::ir::{
        AlertKind, InlineKind, InlineLink, InlineSpan, InlineStyle, MarkdownBlockKind,
        TableAlignment,
    };

    fn text(value: &str) -> InlineSpan {
        InlineSpan {
            kind: InlineKind::Text {
                value: value.to_string(),
            },
            style: InlineStyle::default(),
            link: None,
        }
    }

    fn paragraph(value: &str) -> MarkdownBlockKind {
        MarkdownBlockKind::Paragraph {
            inlines: vec![text(value)],
        }
    }

    #[test]
    fn duplicate_identifiers_are_unique() {
        let mut allocator = StableIdAllocator::new();
        let first = allocator.allocate(&MarkdownBlockKind::Rule);
        let second = allocator.allocate(&MarkdownBlockKind::Rule);
        let third = allocator.allocate(&MarkdownBlockKind::Rule);
        assert_ne!(first, second);
        assert_ne!(second, third);
        assert_ne!(first, third);
    }

    #[test]
    fn repeated_content_is_unique_and_stable() {
        let kind = paragraph("hello");
        let mut first = StableIdAllocator::new();
        let prefix = vec![first.allocate(&kind), first.allocate(&kind)];
        let mut second = StableIdAllocator::new();
        let again = vec![second.allocate(&kind), second.allocate(&kind)];
        assert_eq!(prefix, again);
        // Appending to the tail keeps the earlier ids untouched.
        let tail = first.allocate(&MarkdownBlockKind::Rule);
        assert!(!prefix.contains(&tail));
    }

    #[test]
    fn distinct_kinds_and_content_differ() {
        let mut allocator = StableIdAllocator::new();
        let a = allocator.allocate(&paragraph("a"));
        let b = allocator.allocate(&paragraph("b"));
        let c = allocator.allocate(&MarkdownBlockKind::Heading {
            level: 1,
            inlines: vec![text("a")],
        });
        let d = allocator.allocate(&MarkdownBlockKind::Rule);
        let mut ids = vec![a, b, c, d];
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 4);
    }

    #[test]
    fn kind_tags_are_distinct() {
        let kinds = [
            paragraph("x"),
            MarkdownBlockKind::Heading {
                level: 2,
                inlines: vec![],
            },
            MarkdownBlockKind::List {
                ordered: false,
                start_index: 1,
                items: vec![],
            },
            MarkdownBlockKind::Quote {
                alert: None,
                child_block_ids: vec![],
            },
            MarkdownBlockKind::Rule,
            MarkdownBlockKind::Code {
                language: None,
                content: String::new(),
                spans: vec![],
                is_closed: true,
            },
            MarkdownBlockKind::Table {
                alignments: vec![],
                headers: vec![],
                rows: vec![],
            },
            MarkdownBlockKind::MathBlock {
                latex: String::new(),
                is_closed: true,
            },
            MarkdownBlockKind::Details {
                summary: vec![],
                child_block_ids: vec![],
            },
            MarkdownBlockKind::FootnoteDefinition {
                label: String::new(),
                child_block_ids: vec![],
            },
        ];
        let mut tags: Vec<u8> = kinds.iter().map(kind_tag).collect();
        tags.sort_unstable();
        tags.dedup();
        assert_eq!(tags.len(), kinds.len());
    }

    #[test]
    fn mutable_tails_do_not_change_content_hash() {
        let open = MarkdownBlockKind::Code {
            language: Some("rust".to_string()),
            content: "fn main() {}".to_string(),
            spans: vec![],
            is_closed: false,
        };
        let closed = MarkdownBlockKind::Code {
            language: Some("rust".to_string()),
            content: "fn main() {}".to_string(),
            spans: vec![],
            is_closed: true,
        };
        assert_eq!(content_hash(&open), content_hash(&closed));

        let quote_a = MarkdownBlockKind::Quote {
            alert: Some(AlertKind::Note),
            child_block_ids: vec![1, 2],
        };
        let quote_b = MarkdownBlockKind::Quote {
            alert: Some(AlertKind::Note),
            child_block_ids: vec![3],
        };
        assert_eq!(content_hash(&quote_a), content_hash(&quote_b));

        let list_a = MarkdownBlockKind::List {
            ordered: true,
            start_index: 3,
            items: vec![],
        };
        let list_b = MarkdownBlockKind::List {
            ordered: true,
            start_index: 3,
            items: vec![crate::ir::MarkdownListItem {
                checked: None,
                child_block_ids: vec![1],
            }],
        };
        assert_eq!(content_hash(&list_a), content_hash(&list_b));
    }

    #[test]
    fn inline_style_and_link_change_hash() {
        let plain = paragraph("hi");
        let bold = MarkdownBlockKind::Paragraph {
            inlines: vec![InlineSpan {
                kind: InlineKind::Text {
                    value: "hi".to_string(),
                },
                style: InlineStyle {
                    bold: true,
                    italic: false,
                    strikethrough: false,
                },
                link: None,
            }],
        };
        let linked = MarkdownBlockKind::Paragraph {
            inlines: vec![InlineSpan {
                kind: InlineKind::Text {
                    value: "hi".to_string(),
                },
                style: InlineStyle::default(),
                link: Some(InlineLink {
                    url: "https://example.com".to_string(),
                    allowed: true,
                }),
            }],
        };
        assert_ne!(content_hash(&plain), content_hash(&bold));
        assert_ne!(content_hash(&plain), content_hash(&linked));
        assert_ne!(content_hash(&bold), content_hash(&linked));
    }

    #[test]
    fn table_alignments_and_headers_change_hash_but_rows_do_not() {
        let base = MarkdownBlockKind::Table {
            alignments: vec![TableAlignment::Left],
            headers: vec![vec![text("h")]],
            rows: vec![],
        };
        let rows = MarkdownBlockKind::Table {
            alignments: vec![TableAlignment::Left],
            headers: vec![vec![text("h")]],
            rows: vec![vec![vec![text("r")]]],
        };
        assert_eq!(content_hash(&base), content_hash(&rows));
        let aligns = MarkdownBlockKind::Table {
            alignments: vec![TableAlignment::Right],
            headers: vec![vec![text("h")]],
            rows: vec![],
        };
        assert_ne!(content_hash(&base), content_hash(&aligns));
        let headers = MarkdownBlockKind::Table {
            alignments: vec![TableAlignment::Left],
            headers: vec![vec![text("other")]],
            rows: vec![],
        };
        assert_ne!(content_hash(&base), content_hash(&headers));
    }

    #[test]
    fn combine_is_order_sensitive() {
        assert_ne!(combine(1, 2, 3), combine(3, 2, 1));
        assert_ne!(combine(1, 2, 3), combine(1, 3, 2));
    }
}
