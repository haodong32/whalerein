//! Flat arena IR.
//!
//! Block containers reference children by index into [`MarkdownDocument::blocks`]
//! instead of nesting Rust enums, so the same values cross UniFFI into Swift and
//! Kotlin without recursive-type support.

/// One block in the document arena.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownBlock {
    /// Document-unique identity, stable while a stream appends to the tail.
    pub stable_id: u64,
    /// Block semantics.
    pub kind: MarkdownBlockKind,
}

/// Every block shape the renderer understands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownBlockKind {
    /// A paragraph of inline spans.
    Paragraph {
        /// Inline content.
        inlines: Vec<InlineSpan>,
    },
    /// An `#`/Setext heading.
    Heading {
        /// Heading level, 1 through 6.
        level: u8,
        /// Inline content.
        inlines: Vec<InlineSpan>,
    },
    /// A list of items.
    List {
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
        alert: Option<AlertKind>,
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
        spans: Vec<HighlightSpan>,
        /// False only for a still-open fence while streaming.
        is_closed: bool,
    },
    /// A pipe table.
    Table {
        /// One alignment per column.
        alignments: Vec<TableAlignment>,
        /// Header cells.
        headers: Vec<Vec<InlineSpan>>,
        /// Body rows, each holding one cell vector per column.
        rows: Vec<Vec<Vec<InlineSpan>>>,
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
        summary: Vec<InlineSpan>,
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownListItem {
    /// `Some(true)`/`Some(false)` for task items; `None` for plain items.
    pub checked: Option<bool>,
    /// Child block indices.
    pub child_block_ids: Vec<u32>,
}

/// One inline span. Arbitrary style/link/kind combinations are expressible
/// without nesting, e.g. a code span inside a link, or bold inline math.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InlineSpan {
    /// Span content.
    pub kind: InlineKind,
    /// Emphasis state.
    pub style: InlineStyle,
    /// Link target when the span is part of a link.
    pub link: Option<InlineLink>,
}

/// Inline content kinds.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum InlineKind {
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct InlineStyle {
    /// Strong emphasis.
    pub bold: bool,
    /// Emphasis.
    pub italic: bool,
    /// Strikethrough.
    pub strikethrough: bool,
}

/// A link target filtered against the allowed scheme list.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InlineLink {
    /// Raw destination.
    pub url: String,
    /// Whether the host may open the destination.
    pub allowed: bool,
}

/// GitHub alert flavours.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlertKind {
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TableAlignment {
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HighlightSpan {
    /// UTF-8 byte offset of the first byte.
    pub start: u32,
    /// UTF-8 byte offset one past the last byte.
    pub end: u32,
    /// Semantic class.
    pub kind: HighlightKind,
}

/// Semantic token classes, mapped 1:1 from tree-sitter capture names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HighlightKind {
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

/// A parsed document: flat block arena plus the ordered root indices.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MarkdownDocument {
    /// All blocks; container children are referenced by index.
    pub blocks: Vec<MarkdownBlock>,
    /// Top-level blocks in document order.
    pub root_ids: Vec<u32>,
}
