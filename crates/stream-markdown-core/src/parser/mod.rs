//! pulldown-cmark event stream to arena IR.
//!
//! The builder walks the event stream once, materialising blocks at their
//! closing event (document order) so `stable_id` allocation stays append-only.
//! Containers keep their open state on an explicit stack, which is also where
//! the nesting-depth cap flattens over-deep quotes and lists into sibling
//! blocks instead of recursing.

pub(crate) mod alerts;
pub(crate) mod details;
pub(crate) mod math;

use std::ops::Range;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::cache::HighlightCache;
use crate::highlight::LanguageRegistry;
use crate::ir::{
    AlertKind, HighlightSpan, InlineKind, InlineLink, InlineSpan, InlineStyle, MarkdownBlock,
    MarkdownBlockKind, MarkdownDocument, MarkdownListItem, TableAlignment,
};
use crate::options::ParseOptions;
use crate::stable_id::StableIdAllocator;

// Test-only accounting for the builder's event-suffix and nesting-depth work,
// so the deep-nesting regression can assert a deterministic bound instead of
// relying on wall time.
#[cfg(test)]
thread_local! {
    static EVENT_SCAN_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FRAME_SCAN_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_builder_work() {
    EVENT_SCAN_WORK.with(|work| work.set(0));
    FRAME_SCAN_WORK.with(|work| work.set(0));
}

#[cfg(test)]
pub(crate) fn take_builder_work() -> (usize, usize) {
    (
        EVENT_SCAN_WORK.with(|work| work.replace(0)),
        FRAME_SCAN_WORK.with(|work| work.replace(0)),
    )
}

#[cfg(test)]
fn record_event_scan_work(events: usize) {
    EVENT_SCAN_WORK.with(|work| work.set(work.get().saturating_add(events)));
}

#[cfg(test)]
fn record_frame_scan_work(frames: usize) {
    FRAME_SCAN_WORK.with(|work| work.set(work.get().saturating_add(frames)));
}

/// Parse Markdown into the arena IR. Never fails.
pub(crate) fn parse_markdown(
    text: &str,
    options: &ParseOptions,
    registry: &LanguageRegistry,
    cache: &mut HighlightCache,
) -> MarkdownDocument {
    let mut ids = StableIdAllocator::new();
    parse_fragment(text, options, registry, cache, &mut ids, 0, 0)
}

#[allow(clippy::too_many_arguments)]
fn parse_fragment(
    source: &str,
    options: &ParseOptions,
    registry: &LanguageRegistry,
    cache: &mut HighlightCache,
    ids: &mut StableIdAllocator,
    base_depth: u16,
    details_depth: u8,
) -> MarkdownDocument {
    let preprocessed = math::preprocess(source, options, details_depth);
    let unclosed_code = options.streaming && preprocessed.unclosed_fence;
    let mut builder = Builder {
        options,
        registry,
        cache,
        ids,
        blocks: Vec::new(),
        roots: Vec::new(),
        frames: Vec::new(),
        fragments: preprocessed.details,
        placeholder_namespace: preprocessed.placeholder_namespace,
        base_depth,
        open_depth: 0,
        details_depth,
        inline: None,
        code: None,
        html_block: None,
        images: Vec::new(),
        emphasis_bold: 0,
        emphasis_italic: 0,
        emphasis_strike: 0,
        link: None,
    };
    builder.process(&preprocessed.text);
    builder.finish(unclosed_code)
}

/// What a run of inline events is being collected into.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InlineTarget {
    Paragraph,
    Heading(u8),
    TableCell,
}

struct InlineState {
    target: InlineTarget,
    spans: Vec<InlineSpan>,
    /// Parallel to `spans`: true only for a solitary unescaped `$` text event.
    raw_dollars: Vec<bool>,
    /// A paragraph pulldown did not wrap in `Paragraph` tags (tight list item).
    implicit: bool,
}

impl InlineState {
    fn new(target: InlineTarget) -> Self {
        Self {
            target,
            spans: Vec::new(),
            raw_dollars: Vec::new(),
            implicit: false,
        }
    }

    fn implicit(target: InlineTarget) -> Self {
        Self {
            target,
            spans: Vec::new(),
            raw_dollars: Vec::new(),
            implicit: true,
        }
    }
}

struct ImageAlt {
    url: String,
    alt: String,
}

struct CodeState {
    language: Option<String>,
    content: String,
}

struct TableState {
    alignments: Vec<TableAlignment>,
    headers: Vec<Vec<InlineSpan>>,
    rows: Vec<Vec<Vec<InlineSpan>>>,
    row: Vec<Vec<InlineSpan>>,
}

enum Frame {
    Quote {
        alert: Option<AlertKind>,
        flattened: bool,
        children: Vec<u32>,
    },
    List {
        ordered: bool,
        start_index: u32,
        flattened: bool,
        items: Vec<MarkdownListItem>,
        children: Vec<u32>,
    },
    Item {
        checked: Option<bool>,
        flattened: bool,
        children: Vec<u32>,
    },
    Footnote {
        label: String,
        flattened: bool,
        children: Vec<u32>,
    },
    Table(TableState),
}

impl Frame {
    /// Containers that consume one level of the nesting budget.
    fn counts_toward_nesting(&self) -> bool {
        matches!(
            self,
            Frame::Quote { .. } | Frame::List { .. } | Frame::Footnote { .. }
        )
    }

    fn is_flattened(&self) -> bool {
        match self {
            Frame::Quote { flattened, .. }
            | Frame::List { flattened, .. }
            | Frame::Item { flattened, .. }
            | Frame::Footnote { flattened, .. } => *flattened,
            Frame::Table(_) => false,
        }
    }

    fn children_mut(&mut self) -> Option<&mut Vec<u32>> {
        match self {
            Frame::Quote { children, .. }
            | Frame::List { children, .. }
            | Frame::Item { children, .. }
            | Frame::Footnote { children, .. } => Some(children),
            Frame::Table(_) => None,
        }
    }
}

struct Builder<'a> {
    options: &'a ParseOptions,
    registry: &'a LanguageRegistry,
    cache: &'a mut HighlightCache,
    ids: &'a mut StableIdAllocator,
    blocks: Vec<MarkdownBlock>,
    roots: Vec<u32>,
    frames: Vec<Frame>,
    fragments: Vec<details::DetailFragment>,
    placeholder_namespace: Option<String>,
    base_depth: u16,
    /// Non-flattened frames on the stack that consume the nesting budget.
    /// Maintained on push/pop so `depth` is O(1) instead of scanning every
    /// open frame on each container start.
    open_depth: u16,
    details_depth: u8,
    inline: Option<InlineState>,
    code: Option<CodeState>,
    html_block: Option<String>,
    images: Vec<ImageAlt>,
    emphasis_bold: u32,
    emphasis_italic: u32,
    emphasis_strike: u32,
    link: Option<InlineLink>,
}

impl<'a> Builder<'a> {
    fn process(&mut self, text: &str) {
        let events: Vec<(Event<'static>, Range<usize>)> =
            Parser::new_ext(text, self.pulldown_options())
                .into_offset_iter()
                .map(|(event, range)| (event.into_static(), range))
                .collect();
        // `is_closed = false` only applies to the trailing, unterminated
        // block, so the paragraph handler needs to know it is last. That flag
        // is true from the last non-`End` event onwards; compute the boundary
        // once instead of rescanning the remaining suffix per event, which
        // was quadratic on long runs of starts or ends (deep nesting).
        let last_content_from = events
            .iter()
            .rposition(|(event, _)| !matches!(event, Event::End(_)))
            .unwrap_or(0);
        #[cfg(test)]
        record_event_scan_work(events.len());
        for (index, (event, range)) in events.iter().enumerate() {
            // `is_closed = false` only applies to the trailing, unterminated
            // block, so the paragraph handler needs to know it is last.
            let last_content = index >= last_content_from;
            self.handle(event, range, text, last_content);
        }
    }

    fn pulldown_options(&self) -> Options {
        let mut options = Options::empty();
        options.insert(Options::ENABLE_STRIKETHROUGH);
        options.insert(Options::ENABLE_FOOTNOTES);
        if self.options.enable_tables {
            options.insert(Options::ENABLE_TABLES);
        }
        if self.options.enable_tasklists {
            options.insert(Options::ENABLE_TASKLISTS);
        }
        if self.options.enable_alerts {
            options.insert(Options::ENABLE_GFM);
        }
        if cfg!(feature = "math") && self.options.enable_math {
            options.insert(Options::ENABLE_MATH);
        }
        options
    }

    fn handle(
        &mut self,
        event: &Event<'static>,
        range: &Range<usize>,
        source: &str,
        last_content: bool,
    ) {
        match event {
            Event::Start(tag) => self.start_tag(tag),
            Event::End(end) => self.end_tag(end, last_content),
            Event::Text(text) => {
                let raw_dollar = is_raw_single_dollar(source, range);
                self.text(text, raw_dollar);
            }
            Event::Code(code) => self.push_inline(InlineKind::Code {
                value: code.to_string(),
            }),
            Event::InlineMath(latex) => self.push_inline(InlineKind::Math {
                latex: latex.to_string(),
            }),
            Event::DisplayMath(latex) => self.display_math(latex),
            Event::Html(html) => match &mut self.html_block {
                Some(buffer) => buffer.push_str(html),
                None => self.push_inline(InlineKind::Text {
                    value: html.to_string(),
                }),
            },
            Event::InlineHtml(html) => {
                if details::is_br_tag(html) {
                    self.push_inline(InlineKind::HardBreak);
                } else {
                    self.push_inline(InlineKind::Text {
                        value: html.to_string(),
                    });
                }
            }
            Event::FootnoteReference(label) => self.push_inline(InlineKind::FootnoteRef {
                label: label.to_string(),
            }),
            Event::SoftBreak => self.push_inline(InlineKind::SoftBreak),
            Event::HardBreak => self.push_inline(InlineKind::HardBreak),
            Event::Rule => {
                self.flush_implicit_paragraph();
                self.emit_block(MarkdownBlockKind::Rule);
            }
            Event::TaskListMarker(checked) => {
                if self.options.enable_tasklists {
                    if let Some(Frame::Item { checked: slot, .. }) = self.frames.last_mut() {
                        *slot = Some(*checked);
                    }
                }
            }
        }
    }

    fn start_tag(&mut self, tag: &Tag<'static>) {
        match tag {
            Tag::Paragraph => {
                self.flush_implicit_paragraph();
                self.inline = Some(InlineState::new(InlineTarget::Paragraph));
            }
            Tag::Heading { level, .. } => {
                self.flush_implicit_paragraph();
                self.inline = Some(InlineState::new(InlineTarget::Heading(heading_level(
                    *level,
                ))));
            }
            Tag::BlockQuote(kind) => {
                self.flush_implicit_paragraph();
                let alert = if self.options.enable_alerts {
                    alerts::alert_from_kind(*kind)
                } else {
                    None
                };
                let flattened = self.at_nesting_capacity();
                self.push_frame(Frame::Quote {
                    alert,
                    flattened,
                    children: Vec::new(),
                });
            }
            Tag::List(start) => {
                self.flush_implicit_paragraph();
                let flattened = self.at_nesting_capacity();
                self.push_frame(Frame::List {
                    ordered: start.is_some(),
                    start_index: start
                        .map(|value| u32::try_from(value).unwrap_or(u32::MAX))
                        .unwrap_or(1),
                    flattened,
                    items: Vec::new(),
                    children: Vec::new(),
                });
            }
            Tag::Item => {
                self.flush_implicit_paragraph();
                let flattened = matches!(
                    self.frames.last(),
                    Some(Frame::List {
                        flattened: true,
                        ..
                    })
                );
                self.push_frame(Frame::Item {
                    checked: None,
                    flattened,
                    children: Vec::new(),
                });
            }
            Tag::FootnoteDefinition(label) => {
                self.flush_implicit_paragraph();
                let flattened = self.at_nesting_capacity();
                self.push_frame(Frame::Footnote {
                    label: label.to_string(),
                    flattened,
                    children: Vec::new(),
                });
            }
            Tag::CodeBlock(kind) => {
                self.flush_implicit_paragraph();
                let language = match kind {
                    CodeBlockKind::Fenced(info) => fence_language(info),
                    CodeBlockKind::Indented => None,
                };
                self.code = Some(CodeState {
                    language,
                    content: String::new(),
                });
            }
            Tag::HtmlBlock => {
                self.flush_implicit_paragraph();
                self.html_block = Some(String::new());
            }
            Tag::Table(alignments) => {
                self.flush_implicit_paragraph();
                self.push_frame(Frame::Table(TableState {
                    alignments: alignments
                        .iter()
                        .map(|value| table_alignment(*value))
                        .collect(),
                    headers: Vec::new(),
                    rows: Vec::new(),
                    row: Vec::new(),
                }));
            }
            Tag::TableHead => {}
            Tag::TableRow => {
                if let Some(Frame::Table(table)) = self.frames.last_mut() {
                    table.row.clear();
                }
            }
            Tag::TableCell => {
                self.inline = Some(InlineState::new(InlineTarget::TableCell));
            }
            Tag::Emphasis => self.emphasis_italic += 1,
            Tag::Strong => self.emphasis_bold += 1,
            Tag::Strikethrough => self.emphasis_strike += 1,
            Tag::Link { dest_url, .. } => {
                self.ensure_paragraph();
                self.link = Some(InlineLink {
                    url: dest_url.to_string(),
                    allowed: link_allowed(dest_url, &self.options.allowed_link_schemes),
                });
            }
            Tag::Image { dest_url, .. } => {
                self.ensure_paragraph();
                self.images.push(ImageAlt {
                    url: dest_url.to_string(),
                    alt: String::new(),
                });
            }
            // Metadata blocks, definition lists and other disabled extensions
            // never reach the builder with the option set above.
            _ => {}
        }
    }

    fn end_tag(&mut self, end: &TagEnd, last_content: bool) {
        match end {
            TagEnd::Paragraph => self.end_paragraph(last_content),
            TagEnd::Heading(_) => self.finish_inline(),
            TagEnd::BlockQuote(_) | TagEnd::List(_) | TagEnd::FootnoteDefinition => {
                self.flush_implicit_paragraph_for(last_content);
                if let Some(frame) = self.pop_frame() {
                    self.close_frame(frame);
                }
            }
            TagEnd::Item => {
                self.flush_implicit_paragraph_for(last_content);
                if let Some(frame) = self.pop_frame() {
                    self.close_frame(frame);
                }
            }
            TagEnd::CodeBlock => self.finish_code_block(),
            TagEnd::HtmlBlock => self.finish_html_block(),
            TagEnd::Table => {
                if let Some(Frame::Table(table)) = self.pop_frame() {
                    self.emit_block(MarkdownBlockKind::Table {
                        alignments: table.alignments,
                        headers: table.headers,
                        rows: table.rows,
                    });
                }
            }
            TagEnd::TableHead => {
                if let Some(Frame::Table(table)) = self.frames.last_mut() {
                    table.headers = std::mem::take(&mut table.row);
                }
            }
            TagEnd::TableRow => {
                if let Some(Frame::Table(table)) = self.frames.last_mut() {
                    let row = std::mem::take(&mut table.row);
                    table.rows.push(row);
                }
            }
            TagEnd::TableCell => self.finish_inline(),
            TagEnd::Emphasis => self.emphasis_italic = self.emphasis_italic.saturating_sub(1),
            TagEnd::Strong => self.emphasis_bold = self.emphasis_bold.saturating_sub(1),
            TagEnd::Strikethrough => {
                self.emphasis_strike = self.emphasis_strike.saturating_sub(1);
            }
            TagEnd::Link => self.link = None,
            TagEnd::Image => {
                if let Some(image) = self.images.pop() {
                    self.push_inline(InlineKind::Image {
                        alt: image.alt,
                        url: image.url,
                    });
                }
            }
            _ => {}
        }
    }

    fn end_paragraph(&mut self, last_content: bool) {
        let Some(state) = self.inline.take() else {
            return;
        };
        if state.target != InlineTarget::Paragraph {
            return;
        }
        self.emit_paragraph(state, last_content);
    }

    fn emit_paragraph(&mut self, state: InlineState, last_content: bool) {
        debug_assert_eq!(state.spans.len(), state.raw_dollars.len());
        #[cfg(feature = "math")]
        if last_content && self.options.streaming && self.options.enable_math {
            if let Some((prefix, latex)) =
                math::split_trailing_unclosed_math(&state.spans, &state.raw_dollars)
            {
                if !prefix.is_empty() {
                    self.emit_block(MarkdownBlockKind::Paragraph { inlines: prefix });
                }
                self.emit_block(MarkdownBlockKind::MathBlock {
                    latex,
                    is_closed: false,
                });
                return;
            }
        }
        let _ = last_content;
        if !state.spans.is_empty() {
            self.emit_block(MarkdownBlockKind::Paragraph {
                inlines: state.spans,
            });
        }
    }

    fn text(&mut self, text: &str, raw_dollar: bool) {
        if let Some(code) = &mut self.code {
            code.content.push_str(text);
            return;
        }
        if let Some(buffer) = &mut self.html_block {
            buffer.push_str(text);
            return;
        }
        self.push_inline_inner(
            InlineKind::Text {
                value: text.to_string(),
            },
            raw_dollar,
        );
    }

    fn display_math(&mut self, latex: &str) {
        if !self.images.is_empty() {
            self.push_inline(InlineKind::Math {
                latex: latex.to_string(),
            });
            return;
        }
        let target = self.inline.as_ref().map(|state| state.target);
        match target {
            Some(InlineTarget::TableCell) | Some(InlineTarget::Heading(_)) => {
                self.push_inline(InlineKind::Math {
                    latex: latex.to_string(),
                });
            }
            Some(InlineTarget::Paragraph) => {
                self.finish_inline();
                self.emit_block(MarkdownBlockKind::MathBlock {
                    latex: latex.to_string(),
                    is_closed: true,
                });
                // The enclosing `Paragraph` tag still has to be closed.
                self.inline = Some(InlineState::new(InlineTarget::Paragraph));
            }
            None => {
                self.emit_block(MarkdownBlockKind::MathBlock {
                    latex: latex.to_string(),
                    is_closed: true,
                });
            }
        }
    }

    fn push_inline(&mut self, kind: InlineKind) {
        self.push_inline_inner(kind, false);
    }

    fn push_inline_inner(&mut self, kind: InlineKind, raw_dollar: bool) {
        if let Some(image) = self.images.last_mut() {
            match &kind {
                InlineKind::Text { value } | InlineKind::Code { value } => {
                    image.alt.push_str(value);
                }
                InlineKind::Math { latex } => image.alt.push_str(latex),
                InlineKind::Image { alt, .. } => image.alt.push_str(alt),
                InlineKind::FootnoteRef { label } => {
                    image.alt.push_str("[^");
                    image.alt.push_str(label);
                    image.alt.push(']');
                }
                InlineKind::SoftBreak | InlineKind::HardBreak => image.alt.push(' '),
            }
            return;
        }
        self.ensure_paragraph();
        let style = InlineStyle {
            bold: self.emphasis_bold > 0,
            italic: self.emphasis_italic > 0,
            strikethrough: self.emphasis_strike > 0,
        };
        let link = self.link.clone();
        if let Some(state) = &mut self.inline {
            state.spans.push(InlineSpan { kind, style, link });
            state.raw_dollars.push(raw_dollar);
        }
    }

    fn ensure_paragraph(&mut self) {
        if self.inline.is_none()
            && self.code.is_none()
            && self.html_block.is_none()
            && self.images.is_empty()
        {
            self.inline = Some(InlineState::implicit(InlineTarget::Paragraph));
        }
    }

    fn flush_implicit_paragraph(&mut self) {
        self.flush_implicit_paragraph_for(false);
    }

    fn flush_implicit_paragraph_for(&mut self, last_content: bool) {
        if self.inline.as_ref().is_some_and(|state| state.implicit) {
            if let Some(state) = self.inline.take() {
                debug_assert!(matches!(state.target, InlineTarget::Paragraph));
                self.emit_paragraph(state, last_content);
            }
        }
    }

    fn finish_inline(&mut self) {
        let Some(state) = self.inline.take() else {
            return;
        };
        match state.target {
            InlineTarget::Paragraph => {
                if !state.spans.is_empty() {
                    self.emit_block(MarkdownBlockKind::Paragraph {
                        inlines: state.spans,
                    });
                }
            }
            InlineTarget::Heading(level) => self.emit_block(MarkdownBlockKind::Heading {
                level,
                inlines: state.spans,
            }),
            InlineTarget::TableCell => {
                if let Some(Frame::Table(table)) = self.frames.last_mut() {
                    table.row.push(state.spans);
                }
            }
        }
    }

    fn finish_code_block(&mut self) {
        let Some(code) = self.code.take() else {
            return;
        };
        if self.options.enable_details {
            if let (Some(namespace), Some(language)) = (
                self.placeholder_namespace.as_deref(),
                code.language.as_deref(),
            ) {
                if let Some(index) = details::placeholder_index(language, namespace) {
                    if let Some(fragment) = self.fragments.get(index).cloned() {
                        self.emit_details(&fragment);
                        return;
                    }
                }
            }
        }
        let spans = self.highlight_block(&code.content, code.language.as_deref());
        self.emit_block(MarkdownBlockKind::Code {
            language: code.language,
            content: code.content,
            spans,
            is_closed: true,
        });
    }

    fn emit_details(&mut self, fragment: &details::DetailFragment) {
        let summary = self.parse_summary(&fragment.summary);
        let nested = if fragment.body.trim().is_empty() {
            MarkdownDocument::default()
        } else {
            let base_depth = self.depth().saturating_add(1);
            parse_fragment(
                &fragment.body,
                self.options,
                self.registry,
                self.cache,
                self.ids,
                base_depth,
                self.details_depth.saturating_add(1),
            )
        };
        let index = u32::try_from(self.blocks.len()).expect("arena length fits u32");
        let offset = index.saturating_add(1);
        let mut child_block_ids = Vec::with_capacity(nested.root_ids.len());
        child_block_ids.extend(nested.root_ids.iter().map(|root| root + offset));
        let kind = MarkdownBlockKind::Details {
            summary,
            child_block_ids,
        };
        let stable_id = self.ids.allocate(&kind);
        self.blocks.push(MarkdownBlock { stable_id, kind });
        for mut block in nested.blocks {
            remap_block_ids(&mut block.kind, offset);
            self.blocks.push(block);
        }
        self.push_block_id(index);
    }

    fn parse_summary(&mut self, source: &str) -> Vec<InlineSpan> {
        let source = source.trim();
        if source.is_empty() {
            return Vec::new();
        }
        let mut scratch = StableIdAllocator::new();
        let document = parse_fragment(
            source,
            self.options,
            self.registry,
            self.cache,
            &mut scratch,
            0,
            self.details_depth.saturating_add(1),
        );
        let mut inlines = Vec::new();
        for block in &document.blocks {
            match &block.kind {
                MarkdownBlockKind::Paragraph {
                    inlines: block_inlines,
                }
                | MarkdownBlockKind::Heading {
                    inlines: block_inlines,
                    ..
                } => inlines.extend(block_inlines.iter().cloned()),
                MarkdownBlockKind::Code { content, .. } => inlines.push(InlineSpan {
                    kind: InlineKind::Text {
                        value: content.clone(),
                    },
                    style: InlineStyle::default(),
                    link: None,
                }),
                MarkdownBlockKind::MathBlock { latex, .. } => inlines.push(InlineSpan {
                    kind: InlineKind::Math {
                        latex: latex.clone(),
                    },
                    style: InlineStyle::default(),
                    link: None,
                }),
                _ => {}
            }
        }
        if inlines.is_empty() {
            inlines.push(InlineSpan {
                kind: InlineKind::Text {
                    value: source.to_string(),
                },
                style: InlineStyle::default(),
                link: None,
            });
        }
        inlines
    }

    fn finish_html_block(&mut self) {
        let Some(raw) = self.html_block.take() else {
            return;
        };
        let text = raw.trim_end_matches(['\n', '\r']).trim_end().to_string();
        if text.is_empty() {
            return;
        }
        self.emit_block(MarkdownBlockKind::Paragraph {
            inlines: vec![InlineSpan {
                kind: InlineKind::Text { value: text },
                style: InlineStyle::default(),
                link: None,
            }],
        });
    }

    fn highlight_block(&mut self, content: &str, language: Option<&str>) -> Vec<HighlightSpan> {
        if !self.options.enable_highlight {
            return Vec::new();
        }
        if content.len() > usize::try_from(self.options.max_highlight_bytes).unwrap_or(usize::MAX) {
            return Vec::new();
        }
        let Some(language) = language else {
            return Vec::new();
        };
        if let Some(whitelist) = &self.options.enabled_languages {
            let canonical = self.registry.canonical(language);
            let permitted = canonical.is_some_and(|canonical| {
                whitelist.iter().any(|wanted| {
                    wanted.eq_ignore_ascii_case(canonical)
                        || self.registry.canonical(wanted) == Some(canonical)
                })
            });
            if !permitted {
                return Vec::new();
            }
        }
        self.registry
            .highlight_with_cache(content, Some(language), self.cache)
    }

    fn close_frame(&mut self, frame: Frame) {
        match frame {
            Frame::Quote {
                alert,
                flattened,
                children,
            } => {
                if flattened {
                    self.promote(children);
                } else {
                    self.emit_block(MarkdownBlockKind::Quote {
                        alert,
                        child_block_ids: children,
                    });
                }
            }
            Frame::List {
                ordered,
                start_index,
                flattened,
                items,
                children,
            } => {
                if flattened {
                    let mut promoted = children;
                    for item in items {
                        promoted.extend(item.child_block_ids);
                    }
                    self.promote(promoted);
                } else {
                    self.emit_block(MarkdownBlockKind::List {
                        ordered,
                        start_index,
                        items,
                    });
                }
            }
            Frame::Item {
                checked,
                flattened,
                children,
            } => {
                if flattened {
                    self.promote(children);
                } else if let Some(Frame::List { items, .. }) = self.frames.last_mut() {
                    items.push(MarkdownListItem {
                        checked,
                        child_block_ids: children,
                    });
                } else {
                    self.promote(children);
                }
            }
            Frame::Footnote {
                label,
                flattened,
                children,
            } => {
                if flattened {
                    self.promote(children);
                } else {
                    self.emit_block(MarkdownBlockKind::FootnoteDefinition {
                        label,
                        child_block_ids: children,
                    });
                }
            }
            Frame::Table(_) => {}
        }
    }

    fn promote(&mut self, ids: Vec<u32>) {
        for id in ids {
            self.push_block_id(id);
        }
    }

    fn emit_block(&mut self, kind: MarkdownBlockKind) {
        let stable_id = self.ids.allocate(&kind);
        let index = u32::try_from(self.blocks.len()).expect("arena length fits u32");
        self.blocks.push(MarkdownBlock { stable_id, kind });
        self.push_block_id(index);
    }

    fn push_block_id(&mut self, index: u32) {
        match self.frames.last_mut() {
            Some(frame) => {
                if let Some(children) = frame.children_mut() {
                    children.push(index);
                }
            }
            None => self.roots.push(index),
        }
    }

    /// Push a container frame, charging the nesting budget it consumes.
    ///
    /// Over-deep containers stay on the stack (flattened) until their end
    /// event, so counting open frames by scanning the stack on every start
    /// was quadratic on a long run of markers. Keeping the count in sync
    /// here and in [`Self::pop_frame`] makes `depth` O(1) with identical
    /// semantics.
    fn push_frame(&mut self, frame: Frame) {
        if frame.counts_toward_nesting() && !frame.is_flattened() {
            self.open_depth = self.open_depth.saturating_add(1);
        }
        self.frames.push(frame);
    }

    /// Pop a container frame and release the nesting budget it consumed.
    fn pop_frame(&mut self) -> Option<Frame> {
        let frame = self.frames.pop()?;
        if frame.counts_toward_nesting() && !frame.is_flattened() {
            self.open_depth = self.open_depth.saturating_sub(1);
        }
        Some(frame)
    }

    /// Container nesting depth of the current position.
    fn depth(&self) -> u16 {
        #[cfg(test)]
        record_frame_scan_work(1);
        self.base_depth.saturating_add(self.open_depth)
    }

    fn at_nesting_capacity(&self) -> bool {
        self.depth() >= u16::from(self.options.max_nesting_depth)
    }

    fn finish(mut self, unclosed_code: bool) -> MarkdownDocument {
        self.flush_implicit_paragraph_for(true);
        while let Some(frame) = self.pop_frame() {
            self.close_frame(frame);
        }
        if unclosed_code {
            // Only the document's trailing block can be the fence that the
            // source scanner saw still open; never retract an earlier closed
            // code block because of unrelated trailing content.
            if let Some(id) = trailing_block_id(&self.blocks, &self.roots) {
                let block = &mut self.blocks[id as usize];
                if let MarkdownBlockKind::Code { is_closed, .. } = &mut block.kind {
                    *is_closed = false;
                }
            }
        }
        MarkdownDocument {
            blocks: self.blocks,
            root_ids: self.roots,
        }
    }
}

/// Follow the document's last path to the final leaf block.
///
/// Containers are emitted after their children (details excepted), so the
/// arena's last entry is not necessarily the trailing content block.
fn trailing_block_id(blocks: &[MarkdownBlock], root_ids: &[u32]) -> Option<u32> {
    let mut current = *root_ids.last()?;
    loop {
        let next = match &blocks.get(current as usize)?.kind {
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
        };
        match next {
            Some(id) => current = id,
            None => return Some(current),
        }
    }
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn table_alignment(alignment: Alignment) -> TableAlignment {
    match alignment {
        Alignment::None => TableAlignment::None,
        Alignment::Left => TableAlignment::Left,
        Alignment::Center => TableAlignment::Center,
        Alignment::Right => TableAlignment::Right,
    }
}

/// True only for an unescaped, non-entity `$` that pulldown emitted as its own
/// text event. Escaped dollars have the backslash outside the event range, so
/// count the preceding backslash run instead of trusting the event text.
fn is_raw_single_dollar(source: &str, range: &Range<usize>) -> bool {
    let bytes = source.as_bytes();
    // Most Text events are not a single `$`. Check that before counting the
    // preceding backslash run; doing the scan first made every event of a long
    // backslash run quadratic even though no dollar was involved.
    if range.start + 1 != range.end || bytes.get(range.start) != Some(&b'$') {
        return false;
    }
    let preceding_backslashes = bytes
        .get(..range.start)
        .unwrap_or_default()
        .iter()
        .rev()
        .take_while(|byte| **byte == b'\\')
        .count();
    #[cfg(test)]
    math::record_backslash_run_work(preceding_backslashes);
    preceding_backslashes % 2 == 0
}

/// First token of a fenced code block info string, raw (never lower cased).
fn fence_language(info: &str) -> Option<String> {
    let token = info.split_whitespace().next()?;
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

/// Whether the host may open `url` under the configured scheme allow-list.
///
/// A destination without a scheme (relative path, anchor, protocol-relative
/// URL) is treated as allowed: it cannot make the kernel or host contact an
/// arbitrary protocol handler on its own. `javascript:`, `file:` and `data:`
/// are rejected because their scheme is not in the list by default.
fn link_allowed(url: &str, allowed_schemes: &[String]) -> bool {
    let url = url.trim();
    if url.is_empty() {
        return false;
    }
    let Some(colon) = url.find(':') else {
        return true;
    };
    let candidate = &url[..colon];
    if candidate.contains('/') || candidate.contains('?') || candidate.contains('#') {
        return true;
    }
    allowed_schemes
        .iter()
        .any(|scheme| scheme.eq_ignore_ascii_case(candidate))
}

fn remap_block_ids(kind: &mut MarkdownBlockKind, offset: u32) {
    match kind {
        MarkdownBlockKind::Quote {
            child_block_ids, ..
        }
        | MarkdownBlockKind::Details {
            child_block_ids, ..
        }
        | MarkdownBlockKind::FootnoteDefinition {
            child_block_ids, ..
        } => {
            for id in child_block_ids {
                *id = id.saturating_add(offset);
            }
        }
        MarkdownBlockKind::List { items, .. } => {
            for item in items {
                for id in &mut item.child_block_ids {
                    *id = id.saturating_add(offset);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{
        details, fence_language, link_allowed, math, reset_builder_work, table_alignment,
        take_builder_work,
    };
    use crate::ir::TableAlignment;
    use crate::{LanguageRegistry, ParseOptions, StreamMarkdownEngine};
    use pulldown_cmark::Alignment;

    fn schemes() -> Vec<String> {
        vec![
            "http".to_string(),
            "https".to_string(),
            "mailto".to_string(),
        ]
    }

    #[test]
    fn fence_language_keeps_first_token_verbatim() {
        assert_eq!(fence_language("Rust"), Some("Rust".to_string()));
        assert_eq!(fence_language("  python  "), Some("python".to_string()));
        assert_eq!(fence_language("rust title=\"x\""), Some("rust".to_string()));
        assert_eq!(fence_language(""), None);
        assert_eq!(fence_language("   "), None);
    }

    #[test]
    fn link_policy_allows_configured_schemes_only() {
        assert!(link_allowed("https://example.com/a", &schemes()));
        assert!(link_allowed("HTTPS://example.com", &schemes()));
        assert!(link_allowed("mailto:a@b.c", &schemes()));
        assert!(!link_allowed("javascript:alert(1)", &schemes()));
        assert!(!link_allowed("file:///etc/passwd", &schemes()));
        assert!(!link_allowed("data:text/html,<b>", &schemes()));
        assert!(!link_allowed("", &schemes()));
        // No scheme: relative and anchor destinations are structurally safe.
        assert!(link_allowed("/docs/page", &schemes()));
        assert!(link_allowed("#anchor", &schemes()));
        assert!(link_allowed("?q=1", &schemes()));
        assert!(link_allowed("//cdn.example.com/x", &schemes()));
        // A custom allow-list is honoured.
        let custom = vec!["slack".to_string()];
        assert!(link_allowed("slack://channel", &custom));
        assert!(!link_allowed("https://example.com", &custom));
    }

    #[test]
    fn alignments_map_one_to_one() {
        assert_eq!(table_alignment(Alignment::None), TableAlignment::None);
        assert_eq!(table_alignment(Alignment::Left), TableAlignment::Left);
        assert_eq!(table_alignment(Alignment::Center), TableAlignment::Center);
        assert_eq!(table_alignment(Alignment::Right), TableAlignment::Right);
    }

    /// Deeply nested list/quote markers used to cost O(n²) in three places:
    /// the per-event `last_content` suffix scan, the per-container `depth`
    /// stack scan, and the per-marker thematic/setext line scan. A 160 KB
    /// nested-marker line took ~17 s on an M-series laptop and a 40 KB line
    /// ~1 s, contradicting the documented linear parsing model.
    ///
    /// Assert the raw work instead of wall time so the regression is
    /// deterministic on a loaded CI host: every counter must stay linear in
    /// the input length, covering nested lists, nested quotes, a flat-list
    /// control and the streaming prefixes a host re-parses while appending.
    #[test]
    fn deeply_nested_markers_do_linear_work() {
        let engine = StreamMarkdownEngine::new(LanguageRegistry::new());
        let cases = [
            // 20k markers = a 40 KB single line; previously ~1 s.
            ("nested-list", "- ".repeat(20_000) + "x", 17usize),
            ("nested-quote", "> ".repeat(20_000) + "x", 17usize),
            // Linear control: flattened sibling items, ~80 KB.
            ("flat-list-control", "- x\n".repeat(20_000), 20_001usize),
        ];
        for (name, input, expected_blocks) in cases {
            reset_builder_work();
            math::reset_marker_scan_work();
            let document = engine.parse_markdown(&input, &ParseOptions::default());
            let (event_work, frame_work) = take_builder_work();
            let marker_work = math::take_marker_scan_work();
            assert_eq!(document.blocks.len(), expected_blocks, "{name}");
            assert_linear_work(name, input.len(), event_work, frame_work, marker_work);
        }
        // The host re-parses each growing prefix while streaming, so a
        // quadratic parser is paid again on every append. Each prefix must
        // stay within the same linear budget on its own.
        for markers in [5_000usize, 10_000, 20_000] {
            let input = "- ".repeat(markers) + "x";
            reset_builder_work();
            math::reset_marker_scan_work();
            let options = ParseOptions {
                streaming: true,
                ..ParseOptions::default()
            };
            let document = engine.parse_markdown(&input, &options);
            let (event_work, frame_work) = take_builder_work();
            let marker_work = math::take_marker_scan_work();
            assert_eq!(document.blocks.len(), 17, "streaming prefix {markers}");
            assert_linear_work(
                &format!("streaming-prefix-{markers}"),
                input.len(),
                event_work,
                frame_work,
                marker_work,
            );
        }
    }

    fn assert_linear_work(
        name: &str,
        bytes: usize,
        event_work: usize,
        frame_work: usize,
        marker_work: usize,
    ) {
        // `- ` markers produce a few events per byte; the three budgets are
        // deliberately loose (8x) but far below the quadratic pre-fix work.
        let budget = bytes * 8;
        let mut exceeded = Vec::new();
        if event_work > budget {
            exceeded.push(format!("event-suffix scan examined {event_work} events"));
        }
        if frame_work > budget {
            exceeded.push(format!("nesting-depth scan examined {frame_work} frames"));
        }
        if marker_work > budget {
            exceeded.push(format!("thematic/setext scan examined {marker_work} bytes"));
        }
        assert!(
            exceeded.is_empty(),
            "{name}: {} for {bytes} input bytes (budget {budget})",
            exceeded.join("; ")
        );
    }

    /// Hostile `<details>` and backslash inputs used to be quadratic in the
    /// pre-pass even after the marker fixes: nested tags rescanned the open
    /// element stack for every start and closing tag, a cross-line inline code
    /// window re-checked every earlier span for every `<details` candidate, and
    /// long backslash runs re-counted the preceding run in both the LaTeX
    /// delimiter rewrite and the raw-single-dollar parity check.
    ///
    /// Assert the raw work instead of wall time so the regression is
    /// deterministic on a loaded CI host: every counter must stay linear in the
    /// input length. The 32k/80k wall-clock backstop lives in
    /// `tests/adversarial_input.rs`.
    #[test]
    fn hostile_html_and_backslash_prepasses_do_linear_work() {
        let engine = StreamMarkdownEngine::new(LanguageRegistry::new());
        let n = 4_000usize;
        let cases = [
            (
                "details-open-close",
                "<details>".repeat(n) + &"</details>".repeat(n),
                9usize,
                ParseOptions::default(),
            ),
            (
                "details-div-nested",
                format!("<details>{}</details>", "<div>".repeat(n)),
                2,
                ParseOptions::default(),
            ),
            (
                "details-p-nested",
                format!(
                    "<details><p>{}{}",
                    "<details>".repeat(n),
                    "</details>".repeat(n + 1)
                ),
                2,
                ParseOptions::default(),
            ),
            (
                "details-unmatched-close",
                format!(
                    "<details><div>{}{}</details>",
                    "<div>".repeat(n),
                    "</span>".repeat(n)
                ),
                2,
                ParseOptions::default(),
            ),
            (
                "details-code-crossline",
                format!("{}`{}\n`", "`a`".repeat(n), "<details>".repeat(n)),
                1,
                ParseOptions::default(),
            ),
            (
                // Every line starts with an unmatched backtick run followed by
                // a `<details` candidate inside one long paragraph. Rebuilding
                // the cross-line inline-code window per line scanned the
                // paragraph once per line; the window is now built once per
                // paragraph.
                "details-code-crossline-multiline",
                "`a <details>\n".repeat(n),
                1,
                ParseOptions::default(),
            ),
            (
                // Repeated unterminated inline HTML tags / autolinks /
                // comments before real math. The protection scan must not
                // rescan the rest of the line for every `<...` candidate.
                "inline-protection-unterminated-quote-tag",
                "<a title=\"".repeat(2_000) + "\\(x\\)",
                1,
                ParseOptions::default(),
            ),
            (
                "inline-protection-unterminated-bare-tag",
                "<a ".repeat(2_000) + "\\(x\\)",
                1,
                ParseOptions::default(),
            ),
            (
                "inline-protection-unterminated-single-quote-tag",
                "<b x='".repeat(2_000) + "\\(x\\)",
                1,
                ParseOptions::default(),
            ),
            (
                "inline-protection-unterminated-autolink",
                "<https://a ".repeat(2_000) + "\\(x\\)",
                1,
                ParseOptions::default(),
            ),
            (
                "inline-protection-unterminated-comment",
                // A leading `<!--` would be a raw HTML block; prefix prose so
                // the inline-comment scanner is the code under test.
                "a ".to_string() + &"<!-- ".repeat(2_000) + "\\(x\\)",
                1,
                ParseOptions::default(),
            ),
            (
                "backslash-run-math",
                "\\".repeat(n),
                1,
                ParseOptions::default(),
            ),
            (
                "backslash-run-math-off",
                "\\".repeat(n),
                1,
                ParseOptions {
                    enable_math: false,
                    ..ParseOptions::default()
                },
            ),
        ];
        let mut failures = Vec::new();
        for (name, input, expected_blocks, options) in cases {
            reset_builder_work();
            math::reset_scan_work();
            math::reset_marker_scan_work();
            math::reset_span_scan_work();
            math::reset_backslash_run_work();
            math::reset_window_scan_work();
            math::reset_protection_scan_work();
            details::reset_summary_scan_work();
            let document = engine.parse_markdown(&input, &options);
            let (event_work, frame_work) = take_builder_work();
            let scan_work = math::take_scan_work();
            let marker_work = math::take_marker_scan_work();
            let span_work = math::take_span_scan_work();
            let backslash_work = math::take_backslash_run_work();
            let window_work = math::take_window_scan_work();
            let protection_work = math::take_protection_scan_work();
            let summary_work = details::take_summary_scan_work();
            assert_eq!(document.blocks.len(), expected_blocks, "{name}");
            // Nested `<details>` bodies recurse up to `MAX_DETAILS_DEPTH` (8),
            // so scans that run once per pre-pass level (and the two
            // classification passes per level) keep a 64x linear budget. The
            // three scans fixed here run only once per tag/candidate and stay
            // within 16x input bytes when linear, versus hundreds of times the
            // input before the fix.
            let linear_budget = input.len() * 16;
            let per_level_budget = input.len() * 64;
            // The inline-slot protection scan runs once per line cache plus once
            // per prose region when closers are searched (up to ~2x per line),
            // so its linear budget is 64x input bytes.
            let protection_budget = input.len() * 64;
            let mut exceeded = Vec::new();
            for (label, work, budget) in [
                ("event-suffix scan", event_work, per_level_budget),
                ("nesting-depth scan", frame_work, per_level_budget),
                ("raw closer/HTML scan", scan_work, per_level_budget),
                ("thematic/setext scan", marker_work, per_level_budget),
                ("inline-code span search", span_work, linear_budget),
                ("backslash parity scan", backslash_work, linear_budget),
                (
                    "cross-line inline-code window scan",
                    window_work,
                    linear_budget,
                ),
                (
                    "inline-slot protection scan",
                    protection_work,
                    protection_budget,
                ),
                ("details summary stack scan", summary_work, linear_budget),
            ] {
                if work > budget {
                    exceeded.push(format!("{label} examined {work} units (budget {budget})"));
                }
            }
            if !exceeded.is_empty() {
                failures.push(format!(
                    "{name} ({} bytes): {}",
                    input.len(),
                    exceeded.join("; ")
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "quadratic work on hostile HTML/backslash input:\n{}",
            failures.join("\n")
        );
    }
}
