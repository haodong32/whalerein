//! `<details><summary>` blocks and `<br>` normalisation.
//!
//! `pulldown-cmark` treats `<details>` as an HTML block (it ends at the first
//! blank line), which cannot express the recursive Markdown body a folded block
//! needs. The source pre-pass therefore cuts complete `<details>...</details>`
//! regions out and replaces each one with a self-delimiting fenced placeholder;
//! the parser turns the placeholder back into a [`crate::MarkdownBlockKind::Details`]
//! block whose body is parsed recursively. Every other raw HTML tag is passed
//! through as safe text.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;

use xxhash_rust::xxh3::xxh3_64;

use super::math::{self, BlockState};

// Test-only accounting for the open-element stack scans in `find_summary_open`,
// so the details pre-pass regression can assert linear work deterministically
// instead of relying on wall time.
#[cfg(test)]
thread_local! {
    static SUMMARY_SCAN_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_summary_scan_work() {
    SUMMARY_SCAN_WORK.with(|work| work.set(0));
}

#[cfg(test)]
pub(crate) fn take_summary_scan_work() -> usize {
    SUMMARY_SCAN_WORK.with(|work| work.replace(0))
}

#[cfg(test)]
fn record_summary_scan_work(steps: usize) {
    SUMMARY_SCAN_WORK.with(|work| work.set(work.get().saturating_add(steps)));
}

/// Reserved fence language prefix for a details placeholder.
pub(crate) const PLACEHOLDER_PREFIX: &str = "__smkd_details_";

/// One extracted `<details>` region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DetailFragment {
    /// Markdown source of the summary.
    pub(crate) summary: String,
    /// Markdown source of the folded body.
    pub(crate) body: String,
}

/// Per-document placeholder namespace that does not occur in `source`.
///
/// Ordinary Markdown must not be able to guess a placeholder language and
/// smuggle a user fence into the details decoder, so each pre-pass derives a
/// source-dependent namespace and extends it until the exact text is absent.
pub(crate) fn placeholder_namespace(source: &str) -> String {
    let mut namespace = format!("{PLACEHOLDER_PREFIX}{:016x}_", xxh3_64(source.as_bytes()));
    while source.contains(&namespace) {
        namespace.push('x');
    }
    namespace
}

/// Fenced placeholder language for the `index`-th extracted details block.
pub(crate) fn placeholder_language(namespace: &str, index: usize) -> String {
    format!("{namespace}{index}__")
}

/// Reverse of [`placeholder_language`] for the namespace that produced it.
pub(crate) fn placeholder_index(language: &str, namespace: &str) -> Option<usize> {
    let language = language.trim();
    let rest = language.strip_prefix(namespace)?;
    let rest = rest.strip_suffix("__")?;
    rest.parse().ok()
}

/// Source text that replaces a details block in the parsed document.
pub(crate) fn placeholder_fence(namespace: &str, index: usize) -> String {
    format!("```{}\n```\n", placeholder_language(namespace, index))
}

/// True for `<br>`, `<br/>`, `<br />` and `</br>` in any case.
pub(crate) fn is_br_tag(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.eq_ignore_ascii_case("<br>")
        || trimmed.eq_ignore_ascii_case("<br/>")
        || trimmed.eq_ignore_ascii_case("<br />")
        || trimmed.eq_ignore_ascii_case("</br>")
}

/// ASCII case-insensitive substring search.
pub(crate) fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

/// Offset of a line-start `<details` opening tag in `line`.
pub(crate) fn find_open_tag(line: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(offset) = find_ci(&line[from..], "<details") {
        let position = from + offset;
        let after = line.as_bytes().get(position + "<details".len()).copied();
        if after.is_none_or(|byte| byte == b'>' || byte.is_ascii_whitespace() || byte == b'/') {
            return Some(position);
        }
        from = position + 1;
    }
    None
}

/// Precomputed mapping from structural `<details` opener byte offsets to their
/// matching closing tag byte ranges `(close_start, close_end)`.
///
/// Built lazily on the first `<details` candidate in a document so repeated
/// unclosed openers before a stray `</details>` fail in O(1) instead of
/// rescanning the remainder of the source once per candidate.
pub(crate) struct CloseIndex {
    pairs: std::collections::HashMap<usize, (usize, usize)>,
    /// Document-wide protected ranges (fenced/indented/inline code and
    /// raw-text HTML), in sorted non-overlapping order.
    protected: Vec<Range<usize>>,
}

impl CloseIndex {
    pub(crate) fn build(source: &str) -> Self {
        let protected = protected_ranges(source);
        let mut stack = Vec::new();
        let mut pairs = std::collections::HashMap::new();
        let mut scanner = TagScanner::new(source, 0, &protected);
        while let Some(tag) = scanner.next_tag() {
            if !tag.name.eq_ignore_ascii_case("details") {
                continue;
            }
            if tag.closing {
                if let Some(open) = stack.pop() {
                    pairs.insert(open, (tag.start, tag.end));
                }
            } else {
                stack.push(tag.start);
            }
        }
        Self { pairs, protected }
    }

    pub(crate) fn has_match(&self, start: usize) -> bool {
        self.pairs.contains_key(&start)
    }

    /// Protected ranges clipped to `[start, end)`, shifted so `start` is zero.
    fn protected_within(&self, start: usize, end: usize) -> Vec<Range<usize>> {
        let first = self.protected.partition_point(|range| range.end <= start);
        let mut ranges = Vec::new();
        for range in &self.protected[first..] {
            if range.start >= end {
                break;
            }
            let clipped_start = range.start.max(start) - start;
            let clipped_end = range.end.min(end) - start;
            if clipped_start < clipped_end {
                ranges.push(clipped_start..clipped_end);
            }
        }
        ranges
    }
}

/// Extract one balanced `<details>...</details>` region starting at `start`.
///
/// The matching close, code/raw-HTML protected ranges and summary structure all
/// come from one document-wide [`CloseIndex`] pass over the source. Computing
/// the body-relative protection and close separately for every extracted block
/// made a document with many complete `<details>` blocks quadratic, and it also
/// disagreed with document-wide block classification for an indented line
/// directly after a lone `<details>` line.
#[cfg(test)]
pub(crate) fn extract(source: &str, start: usize) -> Option<(usize, DetailFragment)> {
    let index = CloseIndex::build(source);
    extract_indexed(source, start, &index)
}

/// Extract using an already built index for `source`.
pub(crate) fn extract_indexed(
    source: &str,
    start: usize,
    index: &CloseIndex,
) -> Option<(usize, DetailFragment)> {
    let &(close_start, close_end) = index.pairs.get(&start)?;
    let rest = source.get(start..)?;
    if !rest
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("<details"))
    {
        return None;
    }
    let opening_end = start + tag_end(rest)?;
    if opening_end > close_start {
        return None;
    }
    let inner = &source[opening_end..close_start];
    let protected = index.protected_within(opening_end, close_start);
    let (summary, body_source) = match find_summary_open(inner, &protected) {
        Some((summary_open, summary_tag_end)) => {
            let leading = inner[..summary_open].trim();
            match find_summary_close(&inner[summary_tag_end..], summary_tag_end, &protected) {
                Some((offset, close_len)) => {
                    let summary_close = summary_tag_end + offset;
                    let body_start = summary_close + close_len;
                    let summary = inner[summary_tag_end..summary_close].trim().to_string();
                    (summary, join_body(leading, inner[body_start..].trim()))
                }
                // An unclosed `<summary>` is not a summary. Keep everything
                // after the opening tag as body instead of skipping the
                // length of a closing tag that does not exist.
                None => (
                    String::new(),
                    join_body(leading, inner[summary_tag_end..].trim()),
                ),
            }
        }
        None => (String::new(), inner.trim().to_string()),
    };
    Some((
        close_end,
        DetailFragment {
            summary,
            body: body_source,
        },
    ))
}

/// Body text that precedes a `<summary>` tag is kept ahead of the text after
/// it; a summary is a label, not a license to drop earlier content.
fn join_body(leading: &str, trailing: &str) -> String {
    match (leading.is_empty(), trailing.is_empty()) {
        (true, _) => trailing.to_string(),
        (false, true) => leading.to_string(),
        (false, false) => format!("{leading}\n\n{trailing}"),
    }
}

/// True when `bytes[index]` is `\n` immediately followed by another newline
/// (`\n\n` or `\n\r\n`, which also covers `\r\n\r\n`). Raw HTML tags cannot
/// cross a blank line.
fn starts_blank_line(bytes: &[u8], index: usize) -> bool {
    bytes[index] == b'\n'
        && (bytes.get(index + 1) == Some(&b'\n')
            || (bytes.get(index + 1) == Some(&b'\r') && bytes.get(index + 2) == Some(&b'\n')))
}

/// Byte offset one past the unquoted `>` that ends the tag starting at
/// `text[0]`. Quoted attribute values may contain `>` or `<`, so the first `>`
/// in the slice is not necessarily the end of the tag. A quote only opens an
/// attribute value after `=` (with optional whitespace); an apostrophe or
/// quotation mark in ordinary tag text cannot swallow the rest of the document.
///
/// An unquoted `<` or a blank line (`\n\n` / `\r\n\r\n`) cannot appear inside
/// an HTML tag, so encountering either aborts the candidate immediately. That
/// both keeps comparison prose like `x <a and y` from swallowing later
/// `<details>`/`<summary>`/`</details>` tags and bounds total `tag_end` work
/// across all `<` candidates to O(N).
fn tag_end(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut quote: Option<u8> = None;
    let mut after_equals = false;
    for (index, &byte) in bytes.iter().enumerate().skip(1) {
        #[cfg(test)]
        math::record_scan_work(1);
        if starts_blank_line(bytes, index) {
            return None;
        }
        match quote {
            Some(expected) if byte == expected => {
                quote = None;
                after_equals = false;
            }
            Some(_) => {}
            None => {
                if byte == b'>' {
                    return Some(index + 1);
                }
                if byte == b'<' {
                    return None;
                }
                if after_equals {
                    if byte.is_ascii_whitespace() {
                        continue;
                    }
                    if byte == b'"' || byte == b'\'' {
                        quote = Some(byte);
                    }
                    after_equals = false;
                } else if byte == b'=' {
                    after_equals = true;
                }
            }
        }
    }
    None
}

/// One HTML tag found outside protected code ranges.
struct ScannedTag<'a> {
    start: usize,
    end: usize,
    name: &'a str,
    closing: bool,
    self_closing: bool,
}

/// One raw-text HTML element: its name and the marker that ends its content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RawTextElement {
    pub(crate) name: &'static str,
    pub(crate) closing: &'static str,
}

/// The raw-text elements recognized as opaque HTML content.
///
/// This table is the single source of truth for raw-text element names and
/// closing markers. Comment/CDATA/processing-instruction/declaration rules
/// live in [`raw_html_construct_after_lt`] right beside it; adding a construct
/// there keeps block classification, protected ranges and structural scanning
/// in sync.
pub(crate) const RAW_TEXT_ELEMENTS: &[RawTextElement] = &[
    RawTextElement {
        name: "pre",
        closing: "</pre>",
    },
    RawTextElement {
        name: "style",
        closing: "</style>",
    },
    RawTextElement {
        name: "script",
        closing: "</script>",
    },
    RawTextElement {
        name: "textarea",
        closing: "</textarea>",
    },
];

/// A raw HTML construct that starts immediately after `<`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RawHtmlConstruct {
    RawText(RawTextElement),
    Comment,
    ProcessingInstruction,
    CData,
    Declaration,
}

impl RawHtmlConstruct {
    /// Byte length of the opening delimiter after `<`, so closing-marker
    /// searches never self-match the opening delimiter (for example `<!-->` or
    /// `<?>`).
    pub(crate) fn opening_len(self) -> usize {
        match self {
            Self::RawText(element) => element.name.len(),
            Self::Comment => 3,               // !--
            Self::ProcessingInstruction => 1, // ?
            Self::CData => 8,                 // ![CDATA[
            Self::Declaration => 1,           // !
        }
    }

    /// Text that ends this construct (case-insensitive search).
    pub(crate) fn end_marker(self) -> &'static str {
        match self {
            Self::RawText(element) => element.closing,
            Self::Comment => "-->",
            Self::ProcessingInstruction => "?>",
            Self::CData => "]]>",
            Self::Declaration => ">",
        }
    }
}

/// The one shared raw-HTML rule set used by details block classification,
/// protected-range trimming and structural tag scanning.
///
/// `after_lt` is the text immediately after the opening `<`. The construct is
/// one of:
/// - a raw-text element from [`RAW_TEXT_ELEMENTS`] whose name is followed by
///   end-of-input, whitespace or `>`, ending at its case-insensitive closing
///   tag;
/// - a comment `<!-- ... -->`;
/// - a processing instruction `<? ... ?>`;
/// - a CDATA section `<![CDATA[ ... ]]>`; or
/// - a declaration `<!` followed by an ASCII letter, ending at `>`.
///
/// These are CommonMark raw HTML blocks types 1–5. Raw-text elements are
/// opaque to the structural scanner (so a `<summary>`/`</details>` inside
/// `<pre>`, `<script>`, `<style>` or `<textarea>` is never structure); the
/// other constructs are opaque once their end marker is found.
pub(crate) fn raw_html_construct_after_lt(after_lt: &str) -> Option<RawHtmlConstruct> {
    for element in RAW_TEXT_ELEMENTS {
        let Some(prefix) = after_lt.get(..element.name.len()) else {
            continue;
        };
        if !prefix.eq_ignore_ascii_case(element.name) {
            continue;
        }
        let tail = &after_lt[element.name.len()..];
        if tail.is_empty()
            || tail.starts_with('>')
            || tail
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            return Some(RawHtmlConstruct::RawText(*element));
        }
    }
    if after_lt.starts_with("!--") {
        return Some(RawHtmlConstruct::Comment);
    }
    if after_lt.starts_with('?') {
        return Some(RawHtmlConstruct::ProcessingInstruction);
    }
    if after_lt.starts_with("![CDATA[") {
        return Some(RawHtmlConstruct::CData);
    }
    if after_lt
        .strip_prefix('!')
        .and_then(|rest| rest.bytes().next())
        .is_some_and(|byte| byte.is_ascii_alphabetic())
    {
        return Some(RawHtmlConstruct::Declaration);
    }
    None
}

/// Looks up a parsed tag name in the shared raw-text element table.
fn raw_text_element(name: &str) -> Option<RawTextElement> {
    RAW_TEXT_ELEMENTS
        .iter()
        .copied()
        .find(|element| element.name.eq_ignore_ascii_case(name))
}

/// Byte offset just past the closing tag for a raw-text element opened before
/// `from`, or `None` when it is never closed.
///
/// Accepts optional ASCII whitespace before `>` (such as `</pre >`) while
/// rejecting longer tag names such as `</prefix>`.
fn raw_text_element_end(text: &str, from: usize, element: RawTextElement) -> Option<usize> {
    let bytes = text.as_bytes();
    let prefix = element.closing.strip_suffix('>').unwrap_or(element.closing);
    let mut cursor = from;
    while let Some(offset) = find_ci(&text[cursor..], prefix) {
        let start = cursor + offset;
        let after = start + prefix.len();
        let boundary = bytes
            .get(after)
            .is_some_and(|byte| *byte == b'>' || byte.is_ascii_whitespace());
        if boundary {
            if let Some(end) = tag_end(&text[start..]) {
                return Some(start + end);
            }
        }
        cursor = start + 1;
    }
    None
}

/// Stateful linear-time scanner for HTML tags outside protected code ranges.
///
/// Tracks `last_gt` (computed once via a reverse scan) so once the cursor
/// passes the final `>` in `text`, no further `<` candidates are examined.
struct TagScanner<'a> {
    text: &'a str,
    cursor: usize,
    base: usize,
    protected: &'a [Range<usize>],
    last_gt: Option<usize>,
}

impl<'a> TagScanner<'a> {
    fn new(text: &'a str, base: usize, protected: &'a [Range<usize>]) -> Self {
        let last_gt = text.rfind('>');
        #[cfg(test)]
        math::record_scan_work(match last_gt {
            Some(pos) => text.len() - pos,
            None => text.len(),
        });
        Self {
            text,
            cursor: 0,
            base,
            protected,
            last_gt,
        }
    }

    fn next_tag(&mut self) -> Option<ScannedTag<'a>> {
        let last_gt = self.last_gt?;
        if self.cursor >= last_gt {
            return None;
        }
        let tag = next_html_tag(self.text, self.cursor, self.base, self.protected, last_gt)?;
        self.cursor = tag.end;
        Some(tag)
    }
}

/// Next HTML tag at or after `from` that is not inside protected code.
///
/// Comments, CDATA sections, declarations and processing instructions are
/// skipped as opaque spans using [`raw_html_construct_after_lt`]; raw-text
/// elements are skipped through their shared closing marker. Tag attributes
/// are skipped through their closing `>`, so a `<summary>` that only exists
/// inside another tag's attribute is never mistaken for structure.
fn next_html_tag<'a>(
    text: &'a str,
    from: usize,
    base: usize,
    protected: &[Range<usize>],
    last_gt: usize,
) -> Option<ScannedTag<'a>> {
    let bytes = text.as_bytes();
    let mut cursor = from;
    while cursor < last_gt {
        let offset = match find_ci(&text[cursor..last_gt], "<") {
            Some(offset) => offset,
            None => {
                #[cfg(test)]
                math::record_scan_work(last_gt - cursor);
                return None;
            }
        };
        let start = cursor + offset;
        #[cfg(test)]
        math::record_scan_work(offset + 1);
        // Skip a candidate that sits inside fenced/indented/inline code or a
        // raw-text HTML block.
        let absolute = base + start;
        let index = protected.partition_point(|range| range.end <= absolute);
        if let Some(range) = protected.get(index) {
            if range.start <= absolute {
                cursor = range
                    .end
                    .saturating_sub(base)
                    .max(start + 1)
                    .min(bytes.len());
                continue;
            }
        }
        let after = start + 1;
        let first = *bytes.get(after)?;
        if first == b'!' || first == b'?' {
            if let Some(construct) = raw_html_construct_after_lt(&text[after..]) {
                let marker = construct.end_marker();
                let content_start = after + construct.opening_len();
                let close = find_ci(&text[content_start..], marker)?;
                cursor = content_start + close + marker.len();
                continue;
            }
            // Unknown `<!...` markup (not comment, CDATA or declaration): skip
            // to its closing `>`.
            let Some(end) = tag_end(&text[start..]) else {
                cursor = start + 1;
                continue;
            };
            cursor = start + end;
            continue;
        }
        let closing = first == b'/';
        let name_start = if closing { after + 1 } else { after };
        let name_first = *bytes.get(name_start)?;
        if !name_first.is_ascii_alphabetic() {
            cursor = start + 1;
            continue;
        }
        let mut name_end = name_start + 1;
        while name_end < bytes.len()
            && (bytes[name_end].is_ascii_alphanumeric()
                || bytes[name_end] == b'-'
                || bytes[name_end] == b':')
        {
            name_end += 1;
        }
        let boundary = name_end == bytes.len()
            || matches!(
                bytes[name_end],
                b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r' | 0x0c
            );
        if !boundary {
            cursor = start + 1;
            continue;
        }
        // An unterminated/invalid candidate tag must not abort the structural
        // scan for every later `<details>`; treat `<` as ordinary text and
        // resume after it.
        let Some(end) = tag_end(&text[start..]) else {
            cursor = start + 1;
            continue;
        };
        let mut slash = start + end - 1;
        while slash > start && bytes[slash - 1].is_ascii_whitespace() {
            slash -= 1;
        }
        let self_closing = slash > start && bytes[slash - 1] == b'/';
        let name = &text[name_start..name_end];
        if !closing && !self_closing {
            if let Some(element) = raw_text_element(name) {
                if let Some(raw_end) = raw_text_element_end(text, start + end, element) {
                    cursor = raw_end;
                    continue;
                }
                // An unclosed raw-text element runs to the end of the input;
                // no later tag can be structural.
                return None;
            }
        }
        return Some(ScannedTag {
            start,
            end: start + end,
            name,
            closing,
            self_closing,
        });
    }
    None
}

fn is_void_html_element(name: &str) -> bool {
    const VOID: &[&str] = &[
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
        "source", "track", "wbr",
    ];
    VOID.iter()
        .any(|element| name.eq_ignore_ascii_case(element))
}

/// Start tags that close an open `<p>` in button scope before being inserted
/// (HTML "in body" rules). The paragraph rule matters for summary detection:
/// an unclosed `<p>` is closed by the following block tag or by `<summary>`
/// itself, so the summary can still be the details' direct child.
fn closes_open_paragraph(name: &str) -> bool {
    const TAGS: &[&str] = &[
        "address",
        "article",
        "aside",
        "blockquote",
        "center",
        "details",
        "dialog",
        "dir",
        "div",
        "dl",
        "dt",
        "dd",
        "fieldset",
        "figcaption",
        "figure",
        "footer",
        "form",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "header",
        "hgroup",
        "hr",
        "li",
        "listing",
        "main",
        "menu",
        "nav",
        "ol",
        "p",
        "plaintext",
        "pre",
        "section",
        "summary",
        "table",
        "ul",
        "xmp",
    ];
    TAGS.iter().any(|tag| tag.eq_ignore_ascii_case(name))
}

/// Elements that bound `<p>` button scope: a `<summary>` inside one of them
/// does not close a paragraph opened outside it.
fn is_button_scope_boundary(name: &str) -> bool {
    const TAGS: &[&str] = &[
        "applet", "button", "caption", "html", "marquee", "object", "table", "td", "th", "template",
    ];
    TAGS.iter().any(|tag| tag.eq_ignore_ascii_case(name))
}

/// Case-insensitive tag-name key for the open-element position map.
#[derive(Clone, Copy)]
struct AsciiLower<'a>(&'a str);

impl PartialEq for AsciiLower<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.0.eq_ignore_ascii_case(other.0)
    }
}

impl Eq for AsciiLower<'_> {}

impl Hash for AsciiLower<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for byte in self.0.bytes() {
            byte.to_ascii_lowercase().hash(state);
        }
    }
}

/// Open elements for the summary scan, with the lookup tables that replace the
/// per-tag stack rescans.
///
/// The HTML open-element stack only ever grows at the end or loses a suffix, so
/// the topmost open `<p>`, the topmost button-scope boundary and each tag
/// name's open positions are kept as index stacks. Every start and closing tag
/// then costs O(1) amortized; each element is pushed and popped once.
#[derive(Default)]
struct OpenElements<'a> {
    /// All open elements in document order.
    names: Vec<&'a str>,
    /// Open positions for each ASCII-lowercased tag name (topmost last).
    positions: HashMap<AsciiLower<'a>, Vec<usize>>,
    /// Open positions of `<p>` elements.
    paragraphs: Vec<usize>,
    /// Open positions of button-scope boundary elements.
    boundaries: Vec<usize>,
}

impl<'a> OpenElements<'a> {
    fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    fn push(&mut self, name: &'a str) {
        let index = self.names.len();
        let key = AsciiLower(name);
        self.names.push(name);
        if name.eq_ignore_ascii_case("p") {
            self.paragraphs.push(index);
        }
        if is_button_scope_boundary(name) {
            self.boundaries.push(index);
        }
        self.positions.entry(key).or_default().push(index);
    }

    /// Stack index of the topmost open `<p>` in button scope, if any.
    fn paragraph_in_button_scope(&self) -> Option<usize> {
        let paragraph = *self.paragraphs.last()?;
        if self
            .boundaries
            .last()
            .is_some_and(|&boundary| boundary > paragraph)
        {
            None
        } else {
            Some(paragraph)
        }
    }

    /// Stack index of the topmost open element with `name`, if any.
    fn topmost(&self, name: &'a str) -> Option<usize> {
        self.positions
            .get(&AsciiLower(name))
            .and_then(|positions| positions.last().copied())
    }

    /// Drop `names[position..]`, keeping the lookup tables in sync.
    fn truncate(&mut self, position: usize) {
        while self.names.len() > position {
            let index = self.names.len() - 1;
            let name = self.names.pop().expect("index below len");
            let key = AsciiLower(name);
            let remove_key = {
                let positions = self
                    .positions
                    .get_mut(&key)
                    .expect("open element recorded by name");
                debug_assert_eq!(positions.pop(), Some(index));
                positions.is_empty()
            };
            if remove_key {
                self.positions.remove(&key);
            }
            if self.paragraphs.last() == Some(&index) {
                self.paragraphs.pop();
            }
            if self.boundaries.last() == Some(&index) {
                self.boundaries.pop();
            }
        }
    }
}

/// First direct-child `<summary` opening tag in `inner`, with the offset past
/// its closing `>`.
///
/// A summary nested inside another raw HTML element is not a disclosure label;
/// only the direct child found at element depth zero counts. A longer tag name
/// such as `<summaryfoo>` is not a tag, and tags inside attributes, comments or
/// protected code are not structure. Block-level start tags close an open `<p>`
/// in button scope first, matching HTML parsing, so `<details><p>intro
/// <summary>Label</summary>` still finds its label.
fn find_summary_open(inner: &str, protected: &[Range<usize>]) -> Option<(usize, usize)> {
    let mut scanner = TagScanner::new(inner, 0, protected);
    let mut open = OpenElements::default();
    while let Some(tag) = scanner.next_tag() {
        #[cfg(test)]
        record_summary_scan_work(1);
        if !tag.closing && closes_open_paragraph(tag.name) {
            #[cfg(test)]
            record_summary_scan_work(1);
            if let Some(position) = open.paragraph_in_button_scope() {
                open.truncate(position);
            }
        }
        if !tag.closing && tag.name.eq_ignore_ascii_case("summary") && open.is_empty() {
            return Some((tag.start, tag.end));
        }
        if tag.closing {
            #[cfg(test)]
            record_summary_scan_work(1);
            if let Some(position) = open.topmost(tag.name) {
                open.truncate(position);
            }
        } else if !tag.self_closing && !is_void_html_element(tag.name) {
            open.push(tag.name);
            #[cfg(test)]
            record_summary_scan_work(1);
        }
    }
    None
}

/// Offset and byte length of the first real `</summary>` end tag after the
/// summary opening tag, skipping attributes, comments and protected code.
fn find_summary_close(
    rest: &str,
    base: usize,
    protected: &[Range<usize>],
) -> Option<(usize, usize)> {
    let mut scanner = TagScanner::new(rest, base, protected);
    while let Some(tag) = scanner.next_tag() {
        if tag.closing && tag.name.eq_ignore_ascii_case("summary") {
            return Some((tag.start, tag.end - tag.start));
        }
    }
    None
}

/// Byte ranges that cannot contain structural `<details>` tags: fenced,
/// indented and raw-text HTML blocks reported by the shared block scanner, plus
/// inline code spans in each paragraph/HTML chunk.
///
/// A raw-text HTML block protects only through its end marker, so a
/// `</details>` after a raw-text element that closes mid-line stays structural
/// even when preceding code lines share the protected run.
///
/// Inline code spans are paired per paragraph/block chunk, not over the whole
/// document: a literal stray backtick in one paragraph must never pair with a
/// literal stray backtick in a later paragraph and mark a real
/// `<details>...</details>` pair as code.
fn protected_ranges(body: &str) -> Vec<Range<usize>> {
    #[cfg(test)]
    math::record_scan_work(body.len());
    let mut blocks = BlockState::new();
    let mut code_ranges: Vec<Range<usize>> = Vec::new();
    let mut cursor = 0usize;
    while cursor < body.len() {
        let end = body[cursor..]
            .find('\n')
            .map_or(body.len(), |offset| cursor + offset);
        let line = &body[cursor..end];
        if let Some(protected_end) = blocks.details_protected_end(line) {
            let protected_end = protected_end.min(line.len());
            let range_end = if protected_end == line.len() && end < body.len() {
                end + 1
            } else {
                cursor + protected_end
            };
            if range_end > cursor {
                let contiguous = code_ranges.last().is_some_and(|last| last.end == cursor);
                if contiguous {
                    if let Some(last) = code_ranges.last_mut() {
                        last.end = range_end;
                    }
                } else {
                    code_ranges.push(cursor..range_end);
                }
            }
        }
        cursor = if end < body.len() {
            end + 1
        } else {
            body.len()
        };
    }
    code_ranges.retain(|range| range.start < range.end);
    let mut protected = code_ranges.clone();
    for chunk in math::inline_code_chunks(body) {
        push_inline_code_spans(body, chunk.start, chunk.end, &mut protected);
    }
    merge_ranges(protected)
}

fn push_inline_code_spans(body: &str, start: usize, end: usize, protected: &mut Vec<Range<usize>>) {
    if start >= end {
        return;
    }
    protected.extend(
        math::inline_code_spans(&body[start..end])
            .into_iter()
            .map(|span| start + span.start..start + span.end),
    );
}

fn merge_ranges(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_by_key(|range| (range.start, range.end));
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        if let Some(last) = merged.last_mut() {
            if range.start <= last.end {
                if range.end > last.end {
                    last.end = range.end;
                }
                continue;
            }
        }
        merged.push(range);
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::{
        extract, find_ci, find_open_tag, is_br_tag, placeholder_fence, placeholder_index,
        placeholder_language, placeholder_namespace, DetailFragment,
    };

    #[test]
    fn placeholder_round_trips() {
        let namespace = placeholder_namespace("source");
        let language = placeholder_language(&namespace, 7);
        assert_eq!(placeholder_index(&language, &namespace), Some(7));
        assert_eq!(placeholder_index(language.trim(), &namespace), Some(7));
        assert_eq!(placeholder_index("rust", &namespace), None);
        assert_eq!(placeholder_index("__smkd_details_x__", &namespace), None);
        assert_eq!(placeholder_index("__smkd_details_0__", &namespace), None);
        assert!(placeholder_fence(&namespace, 1).contains(&placeholder_language(&namespace, 1)));
    }

    #[test]
    fn placeholder_namespace_is_absent_from_the_source() {
        let source = "user text";
        let namespace = placeholder_namespace(source);
        assert!(!source.contains(&namespace));

        let mut adversarial = source.to_string();
        adversarial.push_str(&namespace);
        let namespace = placeholder_namespace(&adversarial);
        assert!(!adversarial.contains(&namespace));
    }

    #[test]
    fn br_tags_are_recognised() {
        assert!(is_br_tag("<br>"));
        assert!(is_br_tag("<BR/>"));
        assert!(is_br_tag("<br />"));
        assert!(is_br_tag("</br>"));
        assert!(!is_br_tag("<b>"));
        assert!(!is_br_tag("<break>"));
    }

    #[test]
    fn find_ci_is_ascii_case_insensitive() {
        assert_eq!(find_ci("xDeTailSy", "details"), Some(1));
        assert_eq!(find_ci("abc", "z"), None);
        assert_eq!(find_ci("abc", ""), None);
        assert_eq!(find_ci("ab", "abc"), None);
    }

    #[test]
    fn find_open_tag_requires_a_tag_boundary() {
        assert_eq!(find_open_tag("<details>"), Some(0));
        assert_eq!(find_open_tag("  <DETAILS open>"), Some(2));
        assert_eq!(find_open_tag("<detailsx>"), None);
        assert_eq!(find_open_tag("<notdetails>"), None);
        assert_eq!(find_open_tag("<detailsx><details>"), Some(10));
        assert_eq!(find_open_tag("no tag"), None);
    }

    fn reference_open_paragraph_in_button_scope(open: &[&str]) -> Option<usize> {
        for (index, element) in open.iter().enumerate().rev() {
            if element.eq_ignore_ascii_case("p") {
                return Some(index);
            }
            if super::is_button_scope_boundary(element) {
                return None;
            }
        }
        None
    }

    fn reference_find_summary_open(
        inner: &str,
        protected: &[std::ops::Range<usize>],
    ) -> Option<(usize, usize)> {
        let mut scanner = super::TagScanner::new(inner, 0, protected);
        let mut open_elements: Vec<&str> = Vec::new();
        while let Some(tag) = scanner.next_tag() {
            if !tag.closing && super::closes_open_paragraph(tag.name) {
                if let Some(position) = reference_open_paragraph_in_button_scope(&open_elements) {
                    open_elements.truncate(position);
                }
            }
            if !tag.closing && tag.name.eq_ignore_ascii_case("summary") && open_elements.is_empty()
            {
                return Some((tag.start, tag.end));
            }
            if tag.closing {
                if let Some(position) = open_elements
                    .iter()
                    .rposition(|open| open.eq_ignore_ascii_case(tag.name))
                {
                    open_elements.truncate(position);
                }
            } else if !tag.self_closing && !super::is_void_html_element(tag.name) {
                open_elements.push(tag.name);
            }
        }
        None
    }

    /// The linear `find_summary_open` tracks the topmost open `<p>` in button
    /// scope and each tag name's open positions incrementally instead of
    /// rescanning the open-element stack per tag. Enumerate every short tag
    /// sequence over the names that affect paragraph scope, closing matches,
    /// void/self-closing handling and summary detection, and require the new
    /// implementation to agree with the original stack scan.
    #[test]
    fn summary_detection_matches_stack_scan_reference() {
        const TAGS: &[&str] = &[
            "<p>",
            "<div>",
            "<button>",
            "<table>",
            "<span>",
            "<summary>",
            "</p>",
            "</div>",
            "</button>",
            "</table>",
            "</span>",
            "</summary>",
            "<div/>",
            "<br>",
            "<DIV>",
            "</P>",
            "<SUMMARY>",
            "</SUMMARY>",
        ];
        fn check(inner: &str) {
            assert_eq!(
                super::find_summary_open(inner, &[]),
                reference_find_summary_open(inner, &[]),
                "summary detection diverged for {inner:?}"
            );
        }
        fn enumerate(tags: &[&str], current: &mut String, depth: usize) {
            check(current);
            if depth == 4 {
                return;
            }
            for tag in tags {
                let len = current.len();
                current.push_str(tag);
                enumerate(tags, current, depth + 1);
                current.truncate(len);
            }
        }
        enumerate(TAGS, &mut String::new(), 0);
        // Longer deterministic sequences cover deep stacks, repeated names and
        // case-insensitive closing matches beyond the exhaustive bound.
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..1_000 {
            let mut inner = String::new();
            for _ in 0..24 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                inner.push_str(TAGS[(state as usize) % TAGS.len()]);
            }
            check(&inner);
        }
    }

    #[test]
    fn extracts_single_line_details() {
        let source = "<details><summary>Sum</summary>Body **bold**</details> tail";
        let (end, fragment) = extract(source, 0).expect("details");
        assert_eq!(fragment.summary, "Sum");
        assert_eq!(fragment.body, "Body **bold**");
        assert_eq!(&source[end..], " tail");
    }

    #[test]
    fn extracts_multiline_details_without_summary() {
        let source = "<details open>\nbody\nline\n</details>\n";
        let (end, fragment) = extract(source, 0).expect("details");
        assert_eq!(fragment.summary, "");
        assert_eq!(fragment.body, "body\nline");
        assert_eq!(end, source.len() - 1);
    }

    #[test]
    fn extracts_nested_details_region() {
        let source = "<details><summary>Outer</summary>A<details><summary>Inner</summary>B</details>C</details>";
        let (end, fragment) = extract(source, 0).expect("details");
        assert_eq!(fragment.summary, "Outer");
        assert_eq!(
            fragment.body,
            "A<details><summary>Inner</summary>B</details>C"
        );
        assert_eq!(end, source.len());
    }

    #[test]
    fn unclosed_details_is_not_extracted() {
        assert!(extract("<details>never closed", 0).is_none());
        assert!(extract("not details", 0).is_none());
    }

    #[test]
    fn raw_text_html_tags_are_not_details_structure() {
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
                "<details><summary>S</summary>\n<!-- </details> -->\n</details>\n",
                "<!-- </details> -->",
            ),
            (
                "<details><summary>S</summary>\n<style>\n</details>\n</style>\n</details>\n",
                "<style>\n</details>\n</style>",
            ),
            (
                "<details><summary>S</summary>\n<textarea>\n</details>\n</textarea>\n</details>\n",
                "<textarea>\n</details>\n</textarea>",
            ),
            (
                "<details><summary>S</summary>\n<?xml version=\"1.0\"\n</details>\n?>\n</details>\n",
                "<?xml version=\"1.0\"\n</details>\n?>",
            ),
            (
                "<details><summary>S</summary>\n<!DOCTYPE html\n</details>\n>\n</details>\n",
                "<!DOCTYPE html\n</details>\n>",
            ),
            (
                "<details><summary>S</summary>\n<![CDATA[ </details> ]]>\n</details>\n",
                "<![CDATA[ </details> ]]>",
            ),
        ] {
            let (end, fragment) =
                extract(source, 0).unwrap_or_else(|| panic!("expected details for {source:?}"));
            assert_eq!(
                &source[end..],
                "\n",
                "outer region must end after the matching closing tag for {source:?}"
            );
            assert_eq!(fragment.summary, "S", "summary for {source:?}");
            assert_eq!(fragment.body, expected_body, "body for {source:?}");
        }
    }

    #[test]
    fn same_line_raw_comment_and_pre_after_summary_are_not_details_structure() {
        for (source, expected_body) in [
            (
                "<details><summary>S</summary><pre></details></pre></details>",
                "<pre></details></pre>",
            ),
            (
                "<details><summary>S</summary><script>const markup = \"</details>\";</script></details>",
                "<script>const markup = \"</details>\";</script>",
            ),
            (
                "<details><summary>S</summary><style>/* </details> */</style></details>",
                "<style>/* </details> */</style>",
            ),
            (
                "<details><summary>S</summary><textarea></details></textarea></details>",
                "<textarea></details></textarea>",
            ),
            (
                "<details><summary>S</summary><!-- </details> --></details>",
                "<!-- </details> -->",
            ),
            (
                "<details><summary>S</summary><![CDATA[ </details> ]]></details>",
                "<![CDATA[ </details> ]]>",
            ),
            (
                "<details><summary>S</summary><?xml version=\"1.0\" </details> ?></details>",
                "<?xml version=\"1.0\" </details> ?>",
            ),
        ] {
            let (end, fragment) =
                extract(source, 0).unwrap_or_else(|| panic!("expected details for {source:?}"));
            assert_eq!(end, source.len(), "region end for {source:?}");
            assert_eq!(fragment.summary, "S", "summary for {source:?}");
            assert_eq!(fragment.body, expected_body, "body for {source:?}");
        }
    }

    #[test]
    fn raw_text_markup_cannot_supply_a_fake_summary_or_early_close() {
        let source = "<details><pre><summary>fake</summary></details></pre><summary>Real</summary>Body</details>";
        let (end, fragment) = extract(source, 0).expect("details");
        assert_eq!(end, source.len());
        assert_eq!(fragment.summary, "Real");
        assert_eq!(
            fragment.body,
            "<pre><summary>fake</summary></details></pre>\n\nBody"
        );
    }

    #[test]
    fn degenerate_comment_pi_and_spaced_raw_text_end_tags_do_not_misclose() {
        for (source, expected_body) in [
            (
                "<details><summary>S</summary><!--> </details> --></details>",
                "<!--> </details> -->",
            ),
            (
                "<details><summary>S</summary><?> </details> ?></details>",
                "<?> </details> ?>",
            ),
            (
                "<details><summary>S</summary><pre></details></pre >after</details>",
                "<pre></details></pre >after",
            ),
        ] {
            let (end, fragment) =
                extract(source, 0).unwrap_or_else(|| panic!("expected details for {source:?}"));
            assert_eq!(end, source.len(), "region end for {source:?}");
            assert_eq!(fragment.summary, "S", "summary for {source:?}");
            assert_eq!(fragment.body, expected_body, "body for {source:?}");
        }
    }

    #[test]
    fn extraction_reports_plain_fragments() {
        let fragment = DetailFragment {
            summary: "s".to_string(),
            body: "b".to_string(),
        };
        assert_eq!(fragment.body, "b");
    }

    #[test]
    fn unterminated_angle_brackets_after_details_scan_linearly() {
        let cases = [
            format!(
                "<details><summary>s</summary>b</details>{}",
                "<a ".repeat(4_000)
            ),
            format!(
                "<details><summary>s</summary>b</details>{}",
                "<!1".repeat(4_000)
            ),
            format!(
                "<details><summary>s</summary>b</details>{}>",
                "<a ".repeat(4_000)
            ),
            format!(
                "<details><summary>s</summary>b</details>{}>",
                "<!1".repeat(4_000)
            ),
            format!(
                "<details><summary>s</summary>b</details>{}>",
                "<a x=\"<b ".repeat(4_000)
            ),
        ];
        for source in cases {
            crate::parser::math::reset_scan_work();
            let engine = crate::StreamMarkdownEngine::new(crate::LanguageRegistry::new());
            let doc = engine.parse_markdown(&source, &crate::ParseOptions::default());
            let work = crate::parser::math::take_scan_work();
            assert!(
                doc.blocks
                    .iter()
                    .any(|block| matches!(block.kind, crate::MarkdownBlockKind::Details { .. })),
                "details block must still parse"
            );
            assert!(
                work <= source.len() * 64,
                "details tag scan walked {work} steps for {} bytes of input",
                source.len()
            );
        }
    }

    #[test]
    fn unclosed_comparison_angle_brackets_do_not_swallow_details_or_summary() {
        let cases = [
            "Compare x <a and y.\n\n<details><summary>Title</summary>Body</details>",
            "Compare x <a and y.\r\n\r\n<details><summary>Title</summary>Body</details>",
            "Compare x <a title=\"unclosed\n\n<details><summary>Title</summary>Body</details>",
            "<details><summary>Title</summary>Check x <n and m</details>",
            "<details>Check x <a\n<summary>Title</summary>Body</details>",
            "<details data-x=\"<summary>\"><summary>Title</summary>Body</details>",
        ];
        for source in cases {
            let engine = crate::StreamMarkdownEngine::new(crate::LanguageRegistry::new());
            let doc = engine.parse_markdown(source, &crate::ParseOptions::default());
            let details_summary = doc.blocks.iter().find_map(|block| match &block.kind {
                crate::MarkdownBlockKind::Details { summary, .. } => Some(
                    summary
                        .iter()
                        .filter_map(|span| match &span.kind {
                            crate::InlineKind::Text { value } => Some(value.as_str()),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            });
            assert_eq!(
                details_summary.as_deref(),
                Some("Title"),
                "expected Details block with summary \"Title\" for {source:?}"
            );
        }
    }
}
