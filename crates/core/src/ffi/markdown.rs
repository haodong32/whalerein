//! UniFFI projection of the StreamMarkdown kernel IR.
//!
//! The StreamMarkdown kernel (`stream-markdown-core`) is an independent crate
//! with its own plain-Rust IR. UniFFI cannot export foreign types, so this
//! module mirrors the IR in flat `uniffi::Record`/`uniffi::Enum` projections
//! with the same names and payload fields. Rendering, theming, layout,
//! localisation and navigation stay in the platform shells; this module only
//! parses Markdown and highlights code.
//!
//! The engine is built once per process from
//! [`stream_markdown_core::LanguageRegistry::with_enabled_features`] plus the
//! built-in diff highlighter registered as `diff` with the `patch`/`udiff`
//! aliases. Parsing and highlighting are pure functions of their arguments, so
//! the exported functions are safe to call from any thread.
//!
//! Every block, inline, alignment, alert and highlight kind is mapped
//! exhaustively; see the unit tests at the bottom of this file.

use std::sync::{Arc, OnceLock};

use stream_markdown_core as smk;

/// Syntax-highlighter id used for unified diffs.
const DIFF_LANGUAGE: &str = "diff";
/// Extra spellings that resolve to the diff highlighter.
const DIFF_ALIASES: &[&str] = &["patch", "udiff"];

/// Process-wide engine: the language registry is immutable once built.
static ENGINE: OnceLock<smk::StreamMarkdownEngine> = OnceLock::new();

/// Parse-time options mirrored from `stream_markdown_core::ParseOptions`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MarkdownParseOptions {
    /// Mark the trailing open code fence or formula as not yet closed.
    pub streaming: bool,
    /// Enable `$...$`, `$$...$$`, `\(...\)` and `\[...\]` math.
    pub enable_math: bool,
    /// Enable pipe tables.
    pub enable_tables: bool,
    /// Enable `- [ ]`/`- [x]` task items.
    pub enable_tasklists: bool,
    /// Enable GitHub alerts.
    pub enable_alerts: bool,
    /// Enable `<details><summary>` folding blocks.
    pub enable_details: bool,
    /// Enable syntax highlighting for code blocks.
    pub enable_highlight: bool,
    /// Runtime language allow-list; `None` allows every registered language.
    pub enabled_languages: Option<Vec<String>>,
    /// Link schemes the host may open.
    pub allowed_link_schemes: Vec<String>,
    /// Nesting limit; deeper containers are flattened into plain blocks.
    pub max_nesting_depth: u8,
    /// Code blocks larger than this many bytes skip highlighting.
    pub max_highlight_bytes: u32,
}

impl Default for MarkdownParseOptions {
    fn default() -> Self {
        smk::ParseOptions::default().into()
    }
}

impl From<smk::ParseOptions> for MarkdownParseOptions {
    fn from(options: smk::ParseOptions) -> Self {
        Self {
            streaming: options.streaming,
            enable_math: options.enable_math,
            enable_tables: options.enable_tables,
            enable_tasklists: options.enable_tasklists,
            enable_alerts: options.enable_alerts,
            enable_details: options.enable_details,
            enable_highlight: options.enable_highlight,
            enabled_languages: options.enabled_languages,
            allowed_link_schemes: options.allowed_link_schemes,
            max_nesting_depth: options.max_nesting_depth,
            max_highlight_bytes: options.max_highlight_bytes,
        }
    }
}

impl From<MarkdownParseOptions> for smk::ParseOptions {
    fn from(options: MarkdownParseOptions) -> Self {
        Self {
            streaming: options.streaming,
            enable_math: options.enable_math,
            enable_tables: options.enable_tables,
            enable_tasklists: options.enable_tasklists,
            enable_alerts: options.enable_alerts,
            enable_details: options.enable_details,
            enable_highlight: options.enable_highlight,
            enabled_languages: options.enabled_languages,
            allowed_link_schemes: options.allowed_link_schemes,
            max_nesting_depth: options.max_nesting_depth,
            max_highlight_bytes: options.max_highlight_bytes,
        }
    }
}

/// A parsed document: flat block arena plus the ordered root indices.
#[derive(Debug, Clone, Default, PartialEq, Eq, uniffi::Record)]
pub struct MarkdownDocument {
    /// All blocks; container children are referenced by index.
    pub blocks: Vec<MarkdownBlock>,
    /// Top-level blocks in document order.
    pub root_ids: Vec<u32>,
}

/// One block in the document arena.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MarkdownBlock {
    /// Document-unique identity, stable while a stream appends to the tail.
    pub stable_id: u64,
    /// Block semantics.
    pub kind: MarkdownBlockKind,
}

/// Every block shape the renderer understands.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MarkdownBlockKind {
    /// A paragraph of inline spans.
    Paragraph {
        /// Inline content.
        inlines: Vec<MarkdownInlineSpan>,
    },
    /// An `#`/Setext heading.
    Heading {
        /// Heading level, 1 through 6.
        level: u8,
        /// Inline content.
        inlines: Vec<MarkdownInlineSpan>,
    },
    /// A list of items.
    ///
    /// The projection calls this `ListBlock` rather than `List`: Kotlin
    /// generates one nested class per variant, and a variant named `List`
    /// shadows `kotlin.collections.List` inside the sealed class, which breaks
    /// every sibling `List<...>` payload. The core IR keeps the `List` name.
    ListBlock {
        /// Ordered lists render their start index; unordered lists ignore it.
        ordered: bool,
        /// First ordinal for ordered lists.
        start_index: u32,
        /// List items.
        items: Vec<MarkdownListItem>,
    },
    /// A block quote, optionally a GitHub alert.
    Quote {
        /// Alert flavour when the first paragraph is an alert marker.
        alert: Option<MarkdownAlertKind>,
        /// Child block indices.
        child_block_ids: Vec<u32>,
    },
    /// A horizontal rule.
    Rule,
    /// A fenced code block.
    Code {
        /// Raw fence info string without leading/trailing whitespace.
        language: Option<String>,
        /// Literal code.
        content: String,
        /// Highlight spans in UTF-8 byte offsets.
        spans: Vec<MarkdownHighlightSpan>,
        /// False only for a still-open fence while streaming.
        is_closed: bool,
    },
    /// A pipe table.
    Table {
        /// One alignment per column.
        alignments: Vec<MarkdownTableAlignment>,
        /// Header cells.
        headers: Vec<Vec<MarkdownInlineSpan>>,
        /// Body rows, each holding one cell vector per column.
        rows: Vec<Vec<Vec<MarkdownInlineSpan>>>,
    },
    /// A block-level formula.
    MathBlock {
        /// LaTeX source without the delimiters.
        latex: String,
        /// False only for a still-open `$$`/`\[` while streaming.
        is_closed: bool,
    },
    /// An HTML `<details>` block.
    Details {
        /// Inline summary content.
        summary: Vec<MarkdownInlineSpan>,
        /// Child block indices.
        child_block_ids: Vec<u32>,
    },
    /// A footnote definition.
    FootnoteDefinition {
        /// Footnote label without brackets.
        label: String,
        /// Child block indices.
        child_block_ids: Vec<u32>,
    },
}

/// One list item.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MarkdownListItem {
    /// `Some(true)`/`Some(false)` for task items; `None` for plain items.
    pub checked: Option<bool>,
    /// Child block indices.
    pub child_block_ids: Vec<u32>,
}

/// One inline span. Arbitrary style/link/kind combinations are expressible
/// without nesting, e.g. a code span inside a link, or bold inline math.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MarkdownInlineSpan {
    /// Span content.
    pub kind: MarkdownInlineKind,
    /// Emphasis state.
    pub style: MarkdownInlineStyle,
    /// Link target when the span is part of a link.
    pub link: Option<MarkdownInlineLink>,
}

/// Inline content kinds.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MarkdownInlineKind {
    /// Literal text.
    Text {
        /// Text content.
        value: String,
    },
    /// A soft line break that may reflow.
    SoftBreak,
    /// A hard line break.
    HardBreak,
    /// An inline code span.
    Code {
        /// Literal code text.
        value: String,
    },
    /// An inline formula.
    Math {
        /// LaTeX source without the delimiters.
        latex: String,
    },
    /// An image reference. Never fetched by the kernel.
    Image {
        /// Alternative text.
        alt: String,
        /// Image URL.
        url: String,
    },
    /// A footnote reference.
    FootnoteRef {
        /// Footnote label without brackets.
        label: String,
    },
}

/// Emphasis flags for one inline span.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, uniffi::Record)]
pub struct MarkdownInlineStyle {
    /// Strong emphasis.
    pub bold: bool,
    /// Emphasis.
    pub italic: bool,
    /// Strikethrough.
    pub strikethrough: bool,
}

/// A link target filtered against the allowed scheme list.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MarkdownInlineLink {
    /// Raw destination.
    pub url: String,
    /// Whether the host may open the destination.
    pub allowed: bool,
}

/// GitHub alert flavours.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MarkdownAlertKind {
    /// `[!NOTE]`
    Note,
    /// `[!TIP]`
    Tip,
    /// `[!IMPORTANT]`
    Important,
    /// `[!WARNING]`
    Warning,
    /// `[!CAUTION]`
    Caution,
}

/// Table column alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MarkdownTableAlignment {
    /// No explicit alignment.
    None,
    /// Left aligned.
    Left,
    /// Centered.
    Center,
    /// Right aligned.
    Right,
}

/// One run of semantically highlighted code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct MarkdownHighlightSpan {
    /// UTF-8 byte offset of the first byte.
    pub start: u32,
    /// UTF-8 byte offset one past the last byte.
    pub end: u32,
    /// Semantic class.
    pub kind: MarkdownHighlightKind,
}

/// Semantic token classes, mapped 1:1 from the kernel's highlight kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MarkdownHighlightKind {
    /// Keywords.
    Keyword,
    /// Type names.
    Type,
    /// Function names.
    Function,
    /// Method names.
    Method,
    /// Properties.
    Property,
    /// Variables.
    Variable,
    /// Parameters.
    Parameter,
    /// String literals.
    String,
    /// Escape sequences.
    Escape,
    /// Numeric literals.
    Number,
    /// Constants.
    Constant,
    /// Comments.
    Comment,
    /// Operators.
    Operator,
    /// Punctuation.
    Punctuation,
    /// Attributes and decorators.
    Attribute,
    /// Tags.
    Tag,
    /// Added diff lines.
    DiffAdd,
    /// Removed diff lines.
    DiffDelete,
    /// Diff hunk headers.
    DiffHunk,
}

impl From<smk::MarkdownBlockKind> for MarkdownBlockKind {
    fn from(kind: smk::MarkdownBlockKind) -> Self {
        use smk::MarkdownBlockKind as Core;
        match kind {
            Core::Paragraph { inlines } => Self::Paragraph {
                inlines: map_inlines(inlines),
            },
            Core::Heading { level, inlines } => Self::Heading {
                level,
                inlines: map_inlines(inlines),
            },
            Core::List {
                ordered,
                start_index,
                items,
            } => Self::ListBlock {
                ordered,
                start_index,
                items: items.into_iter().map(MarkdownListItem::from).collect(),
            },
            Core::Quote {
                alert,
                child_block_ids,
            } => Self::Quote {
                alert: alert.map(MarkdownAlertKind::from),
                child_block_ids,
            },
            Core::Rule => Self::Rule,
            Core::Code {
                language,
                content,
                spans,
                is_closed,
            } => Self::Code {
                language,
                content,
                spans: spans.into_iter().map(MarkdownHighlightSpan::from).collect(),
                is_closed,
            },
            Core::Table {
                alignments,
                headers,
                rows,
            } => Self::Table {
                alignments: alignments
                    .into_iter()
                    .map(MarkdownTableAlignment::from)
                    .collect(),
                headers: headers.into_iter().map(map_inlines).collect(),
                rows: rows
                    .into_iter()
                    .map(|row| row.into_iter().map(map_inlines).collect())
                    .collect(),
            },
            Core::MathBlock { latex, is_closed } => Self::MathBlock { latex, is_closed },
            Core::Details {
                summary,
                child_block_ids,
            } => Self::Details {
                summary: map_inlines(summary),
                child_block_ids,
            },
            Core::FootnoteDefinition {
                label,
                child_block_ids,
            } => Self::FootnoteDefinition {
                label,
                child_block_ids,
            },
        }
    }
}

impl From<smk::MarkdownBlock> for MarkdownBlock {
    fn from(block: smk::MarkdownBlock) -> Self {
        Self {
            stable_id: block.stable_id,
            kind: block.kind.into(),
        }
    }
}

impl From<smk::MarkdownDocument> for MarkdownDocument {
    fn from(document: smk::MarkdownDocument) -> Self {
        Self {
            blocks: document
                .blocks
                .into_iter()
                .map(MarkdownBlock::from)
                .collect(),
            root_ids: document.root_ids,
        }
    }
}

impl From<smk::MarkdownListItem> for MarkdownListItem {
    fn from(item: smk::MarkdownListItem) -> Self {
        Self {
            checked: item.checked,
            child_block_ids: item.child_block_ids,
        }
    }
}

impl From<smk::InlineSpan> for MarkdownInlineSpan {
    fn from(span: smk::InlineSpan) -> Self {
        Self {
            kind: span.kind.into(),
            style: span.style.into(),
            link: span.link.map(MarkdownInlineLink::from),
        }
    }
}

impl From<smk::InlineKind> for MarkdownInlineKind {
    fn from(kind: smk::InlineKind) -> Self {
        use smk::InlineKind as Core;
        match kind {
            Core::Text { value } => Self::Text { value },
            Core::SoftBreak => Self::SoftBreak,
            Core::HardBreak => Self::HardBreak,
            Core::Code { value } => Self::Code { value },
            Core::Math { latex } => Self::Math { latex },
            Core::Image { alt, url } => Self::Image { alt, url },
            Core::FootnoteRef { label } => Self::FootnoteRef { label },
        }
    }
}

impl From<smk::InlineStyle> for MarkdownInlineStyle {
    fn from(style: smk::InlineStyle) -> Self {
        Self {
            bold: style.bold,
            italic: style.italic,
            strikethrough: style.strikethrough,
        }
    }
}

impl From<smk::InlineLink> for MarkdownInlineLink {
    fn from(link: smk::InlineLink) -> Self {
        Self {
            url: link.url,
            allowed: link.allowed,
        }
    }
}

impl From<smk::AlertKind> for MarkdownAlertKind {
    fn from(kind: smk::AlertKind) -> Self {
        use smk::AlertKind as Core;
        match kind {
            Core::Note => Self::Note,
            Core::Tip => Self::Tip,
            Core::Important => Self::Important,
            Core::Warning => Self::Warning,
            Core::Caution => Self::Caution,
        }
    }
}

impl From<smk::TableAlignment> for MarkdownTableAlignment {
    fn from(alignment: smk::TableAlignment) -> Self {
        use smk::TableAlignment as Core;
        match alignment {
            Core::None => Self::None,
            Core::Left => Self::Left,
            Core::Center => Self::Center,
            Core::Right => Self::Right,
        }
    }
}

impl From<smk::HighlightSpan> for MarkdownHighlightSpan {
    fn from(span: smk::HighlightSpan) -> Self {
        Self {
            start: span.start,
            end: span.end,
            kind: span.kind.into(),
        }
    }
}

impl From<smk::HighlightKind> for MarkdownHighlightKind {
    fn from(kind: smk::HighlightKind) -> Self {
        use smk::HighlightKind as Core;
        match kind {
            Core::Keyword => Self::Keyword,
            Core::Type => Self::Type,
            Core::Function => Self::Function,
            Core::Method => Self::Method,
            Core::Property => Self::Property,
            Core::Variable => Self::Variable,
            Core::Parameter => Self::Parameter,
            Core::String => Self::String,
            Core::Escape => Self::Escape,
            Core::Number => Self::Number,
            Core::Constant => Self::Constant,
            Core::Comment => Self::Comment,
            Core::Operator => Self::Operator,
            Core::Punctuation => Self::Punctuation,
            Core::Attribute => Self::Attribute,
            Core::Tag => Self::Tag,
            Core::DiffAdd => Self::DiffAdd,
            Core::DiffDelete => Self::DiffDelete,
            Core::DiffHunk => Self::DiffHunk,
        }
    }
}

fn map_inlines(inlines: Vec<smk::InlineSpan>) -> Vec<MarkdownInlineSpan> {
    inlines.into_iter().map(MarkdownInlineSpan::from).collect()
}

/// The process-wide engine, built on first use.
fn engine() -> &'static smk::StreamMarkdownEngine {
    ENGINE.get_or_init(|| {
        let mut registry = smk::LanguageRegistry::with_enabled_features();
        if registry
            .register_custom(DIFF_LANGUAGE, DIFF_ALIASES, Arc::new(smk::DiffHighlighter))
            .is_err()
        {
            // A duplicate registration means the build already provides the
            // diff language; using that registry is equivalent for callers.
            registry = smk::LanguageRegistry::with_enabled_features();
        }
        smk::StreamMarkdownEngine::new(registry)
    })
}

/// Parse Markdown into the flat arena IR. Never fails: unsupported constructs
/// degrade to text and unknown nesting is flattened.
#[uniffi::export]
pub fn parse_markdown(text: String, options: MarkdownParseOptions) -> MarkdownDocument {
    let options: smk::ParseOptions = options.into();
    engine().parse_markdown(&text, &options).into()
}

/// Highlight one code block. Unknown or filtered languages yield no spans.
#[uniffi::export]
pub fn highlight_code(code: String, language: Option<String>) -> Vec<MarkdownHighlightSpan> {
    engine()
        .highlight_code(&code, language.as_deref())
        .into_iter()
        .map(MarkdownHighlightSpan::from)
        .collect()
}

/// The kernel's default parse options. The projection has no hidden defaults:
/// every call site passes options explicitly.
#[uniffi::export]
pub fn default_markdown_parse_options() -> MarkdownParseOptions {
    smk::ParseOptions::default().into()
}

#[derive(Debug, Clone, Copy, PartialEq, uniffi::Record)]
pub struct MarkdownMathRenderOptions {
    pub font_size_pt: f32,
    pub scale: f32,
    pub color_rgba: u32,
    pub display_mode: bool,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MarkdownRenderedMath {
    pub width_px: u32,
    pub height_px: u32,
    pub descent_pt: f32,
    pub baseline_fraction: f32,
    pub rgba: Vec<u8>,
}

/// Pre-initializes the optional Rust math typesetter (`math-render` feature).
/// No-op on targets that omit `math-render` (such as iOS, which uses SwiftMath).
#[uniffi::export]
pub fn warm_up_math() {
    #[cfg(feature = "math-render")]
    stream_markdown_math::warm_up();
}

/// Typesets and rasterizes a LaTeX math expression into premultiplied RGBA8888.
/// Returns `None` when `math-render` is disabled or on invalid LaTeX.
#[uniffi::export]
pub fn render_math(
    latex: String,
    options: MarkdownMathRenderOptions,
) -> Option<MarkdownRenderedMath> {
    #[cfg(feature = "math-render")]
    {
        let rendered = stream_markdown_math::render_math(
            &latex,
            stream_markdown_math::MathRenderOptions {
                font_size_pt: options.font_size_pt,
                scale: options.scale,
                color_rgba: options.color_rgba,
                display_mode: options.display_mode,
            },
        )?;
        Some(MarkdownRenderedMath {
            width_px: rendered.width_px,
            height_px: rendered.height_px,
            descent_pt: rendered.descent_pt,
            baseline_fraction: rendered.baseline_fraction,
            rgba: rendered.rgba,
        })
    }
    #[cfg(not(feature = "math-render"))]
    {
        let _ = (latex, options);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smk::{
        AlertKind, HighlightKind, HighlightSpan, InlineKind, InlineLink, InlineSpan, InlineStyle,
        MarkdownBlock as CoreBlock, MarkdownBlockKind as CoreBlockKind,
        MarkdownDocument as CoreDocument, MarkdownListItem as CoreListItem, TableAlignment,
    };

    fn plain(kind: InlineKind) -> InlineSpan {
        InlineSpan {
            kind,
            style: InlineStyle::default(),
            link: None,
        }
    }

    fn styled(kind: InlineKind) -> InlineSpan {
        InlineSpan {
            kind,
            style: InlineStyle {
                bold: true,
                italic: true,
                strikethrough: true,
            },
            link: Some(InlineLink {
                url: "https://example.test/".to_owned(),
                allowed: true,
            }),
        }
    }

    fn every_inline() -> Vec<InlineSpan> {
        vec![
            plain(InlineKind::Text {
                value: "plain".to_owned(),
            }),
            styled(InlineKind::Text {
                value: "styled".to_owned(),
            }),
            plain(InlineKind::SoftBreak),
            plain(InlineKind::HardBreak),
            plain(InlineKind::Code {
                value: "let x = 1;".to_owned(),
            }),
            plain(InlineKind::Math {
                latex: "x^2".to_owned(),
            }),
            plain(InlineKind::Image {
                alt: "alt".to_owned(),
                url: "https://example.test/image.png".to_owned(),
            }),
            plain(InlineKind::FootnoteRef {
                label: "note".to_owned(),
            }),
        ]
    }

    fn every_block_document() -> CoreDocument {
        let inlines = every_inline();
        let blocks = vec![
            CoreBlock {
                stable_id: 1,
                kind: CoreBlockKind::Paragraph {
                    inlines: inlines.clone(),
                },
            },
            CoreBlock {
                stable_id: 2,
                kind: CoreBlockKind::Heading {
                    level: 3,
                    inlines: inlines.clone(),
                },
            },
            CoreBlock {
                stable_id: 3,
                kind: CoreBlockKind::List {
                    ordered: true,
                    start_index: 4,
                    items: vec![
                        CoreListItem {
                            checked: Some(true),
                            child_block_ids: vec![4],
                        },
                        CoreListItem {
                            checked: Some(false),
                            child_block_ids: vec![],
                        },
                        CoreListItem {
                            checked: None,
                            child_block_ids: vec![],
                        },
                    ],
                },
            },
            CoreBlock {
                stable_id: 4,
                kind: CoreBlockKind::Quote {
                    alert: Some(AlertKind::Warning),
                    child_block_ids: vec![5],
                },
            },
            CoreBlock {
                stable_id: 5,
                kind: CoreBlockKind::Rule,
            },
            CoreBlock {
                stable_id: 6,
                kind: CoreBlockKind::Code {
                    language: Some("rust".to_owned()),
                    content: "fn main() {}".to_owned(),
                    spans: vec![
                        HighlightSpan {
                            start: 0,
                            end: 2,
                            kind: HighlightKind::Keyword,
                        },
                        HighlightSpan {
                            start: 3,
                            end: 7,
                            kind: HighlightKind::Function,
                        },
                    ],
                    is_closed: true,
                },
            },
            CoreBlock {
                stable_id: 7,
                kind: CoreBlockKind::Table {
                    alignments: vec![
                        TableAlignment::None,
                        TableAlignment::Left,
                        TableAlignment::Center,
                        TableAlignment::Right,
                    ],
                    headers: vec![
                        inlines.clone(),
                        vec![plain(InlineKind::Text {
                            value: "second".to_owned(),
                        })],
                    ],
                    rows: vec![vec![
                        vec![plain(InlineKind::Text {
                            value: "cell".to_owned(),
                        })],
                        vec![plain(InlineKind::SoftBreak)],
                    ]],
                },
            },
            CoreBlock {
                stable_id: 8,
                kind: CoreBlockKind::MathBlock {
                    latex: "\\int_0^1 x dx".to_owned(),
                    is_closed: false,
                },
            },
            CoreBlock {
                stable_id: 9,
                kind: CoreBlockKind::Details {
                    summary: inlines,
                    child_block_ids: vec![10],
                },
            },
            CoreBlock {
                stable_id: 10,
                kind: CoreBlockKind::FootnoteDefinition {
                    label: "note".to_owned(),
                    child_block_ids: vec![],
                },
            },
        ];
        CoreDocument {
            blocks,
            root_ids: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
        }
    }

    #[test]
    fn projects_every_block_and_inline_variant() {
        let document: MarkdownDocument = every_block_document().into();
        assert_eq!(document.root_ids, (1..=10).collect::<Vec<u32>>());
        assert_eq!(document.blocks.len(), 10);

        let MarkdownBlockKind::Paragraph { inlines } = &document.blocks[0].kind else {
            panic!("projected paragraph");
        };
        assert_eq!(inlines.len(), 8);
        assert_eq!(
            inlines[0],
            MarkdownInlineSpan {
                kind: MarkdownInlineKind::Text {
                    value: "plain".to_owned()
                },
                style: MarkdownInlineStyle::default(),
                link: None,
            }
        );
        assert_eq!(
            inlines[1],
            MarkdownInlineSpan {
                kind: MarkdownInlineKind::Text {
                    value: "styled".to_owned()
                },
                style: MarkdownInlineStyle {
                    bold: true,
                    italic: true,
                    strikethrough: true,
                },
                link: Some(MarkdownInlineLink {
                    url: "https://example.test/".to_owned(),
                    allowed: true,
                }),
            }
        );
        assert_eq!(inlines[2].kind, MarkdownInlineKind::SoftBreak);
        assert_eq!(inlines[3].kind, MarkdownInlineKind::HardBreak);
        assert_eq!(
            inlines[4].kind,
            MarkdownInlineKind::Code {
                value: "let x = 1;".to_owned()
            }
        );
        assert_eq!(
            inlines[5].kind,
            MarkdownInlineKind::Math {
                latex: "x^2".to_owned()
            }
        );
        assert_eq!(
            inlines[6].kind,
            MarkdownInlineKind::Image {
                alt: "alt".to_owned(),
                url: "https://example.test/image.png".to_owned()
            }
        );
        assert_eq!(
            inlines[7].kind,
            MarkdownInlineKind::FootnoteRef {
                label: "note".to_owned()
            }
        );

        assert!(matches!(
            &document.blocks[1].kind,
            MarkdownBlockKind::Heading { level: 3, .. }
        ));
        let MarkdownBlockKind::ListBlock {
            ordered,
            start_index,
            items,
        } = &document.blocks[2].kind
        else {
            panic!("projected list");
        };
        assert!(*ordered);
        assert_eq!(*start_index, 4);
        assert_eq!(
            items,
            &vec![
                MarkdownListItem {
                    checked: Some(true),
                    child_block_ids: vec![4],
                },
                MarkdownListItem {
                    checked: Some(false),
                    child_block_ids: vec![],
                },
                MarkdownListItem {
                    checked: None,
                    child_block_ids: vec![],
                },
            ]
        );

        let MarkdownBlockKind::Quote {
            alert,
            child_block_ids,
        } = &document.blocks[3].kind
        else {
            panic!("projected quote");
        };
        assert_eq!(*alert, Some(MarkdownAlertKind::Warning));
        assert_eq!(child_block_ids, &vec![5]);

        assert_eq!(document.blocks[4].kind, MarkdownBlockKind::Rule);

        let MarkdownBlockKind::Code {
            language,
            content,
            spans,
            is_closed,
        } = &document.blocks[5].kind
        else {
            panic!("projected code");
        };
        assert_eq!(language.as_deref(), Some("rust"));
        assert_eq!(content, "fn main() {}");
        assert!(*is_closed);
        assert_eq!(
            spans,
            &vec![
                MarkdownHighlightSpan {
                    start: 0,
                    end: 2,
                    kind: MarkdownHighlightKind::Keyword,
                },
                MarkdownHighlightSpan {
                    start: 3,
                    end: 7,
                    kind: MarkdownHighlightKind::Function,
                },
            ]
        );

        let MarkdownBlockKind::Table {
            alignments,
            headers,
            rows,
        } = &document.blocks[6].kind
        else {
            panic!("projected table");
        };
        assert_eq!(
            alignments,
            &vec![
                MarkdownTableAlignment::None,
                MarkdownTableAlignment::Left,
                MarkdownTableAlignment::Center,
                MarkdownTableAlignment::Right,
            ]
        );
        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0].len(), 8);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].len(), 2);

        let MarkdownBlockKind::MathBlock { latex, is_closed } = &document.blocks[7].kind else {
            panic!("projected math block");
        };
        assert_eq!(latex, "\\int_0^1 x dx");
        assert!(!is_closed);

        let MarkdownBlockKind::Details {
            summary,
            child_block_ids,
        } = &document.blocks[8].kind
        else {
            panic!("projected details");
        };
        assert_eq!(summary.len(), 8);
        assert_eq!(child_block_ids, &vec![10]);

        let MarkdownBlockKind::FootnoteDefinition {
            label,
            child_block_ids,
        } = &document.blocks[9].kind
        else {
            panic!("projected footnote definition");
        };
        assert_eq!(label, "note");
        assert!(child_block_ids.is_empty());
    }

    #[test]
    fn projects_every_alert_and_highlight_kind() {
        let alerts = [
            (AlertKind::Note, MarkdownAlertKind::Note),
            (AlertKind::Tip, MarkdownAlertKind::Tip),
            (AlertKind::Important, MarkdownAlertKind::Important),
            (AlertKind::Warning, MarkdownAlertKind::Warning),
            (AlertKind::Caution, MarkdownAlertKind::Caution),
        ];
        for (core, projected) in alerts {
            assert_eq!(MarkdownAlertKind::from(core), projected);
        }

        let kinds = [
            (HighlightKind::Keyword, MarkdownHighlightKind::Keyword),
            (HighlightKind::Type, MarkdownHighlightKind::Type),
            (HighlightKind::Function, MarkdownHighlightKind::Function),
            (HighlightKind::Method, MarkdownHighlightKind::Method),
            (HighlightKind::Property, MarkdownHighlightKind::Property),
            (HighlightKind::Variable, MarkdownHighlightKind::Variable),
            (HighlightKind::Parameter, MarkdownHighlightKind::Parameter),
            (HighlightKind::String, MarkdownHighlightKind::String),
            (HighlightKind::Escape, MarkdownHighlightKind::Escape),
            (HighlightKind::Number, MarkdownHighlightKind::Number),
            (HighlightKind::Constant, MarkdownHighlightKind::Constant),
            (HighlightKind::Comment, MarkdownHighlightKind::Comment),
            (HighlightKind::Operator, MarkdownHighlightKind::Operator),
            (
                HighlightKind::Punctuation,
                MarkdownHighlightKind::Punctuation,
            ),
            (HighlightKind::Attribute, MarkdownHighlightKind::Attribute),
            (HighlightKind::Tag, MarkdownHighlightKind::Tag),
            (HighlightKind::DiffAdd, MarkdownHighlightKind::DiffAdd),
            (HighlightKind::DiffDelete, MarkdownHighlightKind::DiffDelete),
            (HighlightKind::DiffHunk, MarkdownHighlightKind::DiffHunk),
        ];
        assert_eq!(kinds.len(), 19);
        for (core, projected) in kinds {
            assert_eq!(MarkdownHighlightKind::from(core), projected);
        }
    }

    #[test]
    fn default_options_mirror_the_kernel_defaults() {
        let projected = default_markdown_parse_options();
        assert_eq!(projected, MarkdownParseOptions::default());
        assert!(!projected.streaming);
        assert!(projected.enable_math);
        assert!(projected.enable_tables);
        assert!(projected.enable_tasklists);
        assert!(projected.enable_alerts);
        assert!(projected.enable_details);
        assert!(projected.enable_highlight);
        assert_eq!(projected.enabled_languages, None);
        assert_eq!(
            projected.allowed_link_schemes,
            vec!["http".to_owned(), "https".to_owned(), "mailto".to_owned()]
        );
        assert_eq!(projected.max_nesting_depth, 16);
        assert_eq!(projected.max_highlight_bytes, 32_768);

        let core: smk::ParseOptions = projected.clone().into();
        assert_eq!(core, smk::ParseOptions::default());
        assert_eq!(MarkdownParseOptions::from(core), projected);
    }

    #[test]
    fn unknown_language_yields_no_spans() {
        assert!(highlight_code("fn main() {}".to_owned(), None).is_empty());
        assert!(highlight_code(
            "fn main() {}".to_owned(),
            Some("definitely-not-a-registered-language".to_owned())
        )
        .is_empty());
    }

    #[test]
    fn preset_common_registers_every_bundled_language() {
        let registry = smk::LanguageRegistry::with_enabled_features();
        let languages = [
            "rust",
            "swift",
            "typescript",
            "javascript",
            "python",
            "go",
            "c",
            "cpp",
            "java",
            "kotlin",
            "bash",
            "json",
            "toml",
            "yaml",
            "html",
            "css",
            "sql",
        ];
        assert_eq!(languages.len(), 17);
        for language in languages {
            assert_eq!(
                registry.canonical(language),
                Some(language),
                "preset-common must register {language}"
            );
        }

        let spans = highlight_code(
            "fn main() {\n    let value: u32 = 1;\n}\n".to_owned(),
            Some("rust".to_owned()),
        );
        assert!(!spans.is_empty(), "rust highlighting must produce spans");
        let code = "fn main() {\n    let value: u32 = 1;\n}\n";
        for span in &spans {
            assert!(span.start <= span.end);
            assert!((span.end as usize) <= code.len());
        }
    }

    #[test]
    fn real_engine_projects_document_invariants() {
        let markdown = concat!(
            "# Heading\n\n",
            "Paragraph with **bold**, *italic*, ~~strike~~, `code`,\n",
            "[link](https://example.test/) and ![alt](https://example.test/i.png).\n\n",
            "> [!WARNING]\n> Quoted text.\n\n",
            "- [x] done\n- [ ] todo\n\n",
            "1. first\n2. second\n\n",
            "| a | b |\n| :- | -: |\n| 1 | 2 |\n\n",
            "```rust\nfn main() {}\n```\n\n",
            "---\n\n",
            "Inline math $x^2$.\n"
        );
        let document = parse_markdown(markdown.to_owned(), default_markdown_parse_options());
        assert!(!document.blocks.is_empty());
        assert!(!document.root_ids.is_empty());
        for root in &document.root_ids {
            assert!(
                (*root as usize) < document.blocks.len(),
                "root id {root} indexes outside the block arena"
            );
        }
        let ids: Vec<u64> = document
            .blocks
            .iter()
            .map(|block| block.stable_id)
            .collect();
        let unique: std::collections::HashSet<u64> = ids.iter().copied().collect();
        assert_eq!(unique.len(), ids.len(), "stable ids must be unique");

        let has_heading = document
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Heading { .. }));
        let has_list = document
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::ListBlock { .. }));
        let has_code = document
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Code { .. }));
        let has_rule = document
            .blocks
            .iter()
            .any(|block| matches!(block.kind, MarkdownBlockKind::Rule));
        assert!(has_heading && has_list && has_code && has_rule);
    }

    #[test]
    fn hostile_input_does_not_panic() {
        let inputs = [
            String::new(),
            "\\".repeat(4_096),
            format!("{}{}", "[".repeat(2_000), "]".repeat(2_000)),
            format!("# {}\n\n{}", "x".repeat(100_000), "`".repeat(5_000)),
            "| a |\n| - |\n| 🦀 |\n```\n\u{0}\u{fffd}\n".to_owned(),
        ];
        for input in inputs {
            let document = parse_markdown(input, default_markdown_parse_options());
            for root in &document.root_ids {
                assert!((*root as usize) < document.blocks.len());
            }
        }
    }
}
