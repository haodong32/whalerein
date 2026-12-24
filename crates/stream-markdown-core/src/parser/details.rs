//! `<details><summary>` blocks and `<br>` normalisation.
//!
//! `pulldown-cmark` treats `<details>` as an HTML block (it ends at the first
//! blank line), which cannot express the recursive Markdown body a folded block
//! needs. The source pre-pass therefore cuts complete `<details>...</details>`
//! regions out and replaces each one with a self-delimiting fenced placeholder;
//! the parser turns the placeholder back into a [`crate::MarkdownBlockKind::Details`]
//! block whose body is parsed recursively. Every other raw HTML tag is passed
//! through as safe text.

use std::ops::Range;

use xxhash_rust::xxh3::xxh3_64;

use super::math::{self, BlockState};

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
}

impl CloseIndex {
    pub(crate) fn build(source: &str) -> Self {
        let protected = protected_ranges(source);
        let mut stack = Vec::new();
        let mut pairs = std::collections::HashMap::new();
        let mut cursor = 0usize;
        while let Some(tag) = next_html_tag(source, cursor, 0, &protected) {
            cursor = tag.end;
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
        Self { pairs }
    }

    pub(crate) fn has_match(&self, start: usize) -> bool {
        self.pairs.contains_key(&start)
    }
}

/// Extract one balanced `<details>...</details>` region starting at `start`.
///
/// Returns the byte offset one past the closing tag and the summary/body
/// sources. Nested details are counted so the outer region ends at the matching
/// closing tag. Tags inside inline code and fenced/indented code blocks are
/// examples, not structure, so they neither open nor close a nested region.
pub(crate) fn extract(source: &str, start: usize) -> Option<(usize, DetailFragment)> {
    let rest = source.get(start..)?;
    if !rest
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("<details"))
    {
        return None;
    }
    let opening_end = start + tag_end(rest)?;
    let body = &source[opening_end..];
    let protected = protected_ranges(body);
    let mut depth = 1usize;
    let mut cursor = 0usize;
    let (close_start, close_end) = loop {
        // One monotone pass over every structural tag: the matching close is
        // simply the next `details` tag that balances the opener. Searching for
        // the next opener and the next closer independently would rescan the
        // rest of the region once per nested tag and make an unclosed run of
        // `<details>` quadratic in the source size.
        let tag = next_html_tag(body, cursor, 0, &protected)?;
        cursor = tag.end;
        if !tag.name.eq_ignore_ascii_case("details") {
            continue;
        }
        if tag.closing {
            depth -= 1;
            if depth == 0 {
                break (opening_end + tag.start, opening_end + tag.end);
            }
        } else {
            depth += 1;
        }
    };
    let inner = &source[opening_end..close_start];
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

/// Byte offset one past the unquoted `>` that ends the tag starting at
/// `text[0]`. Quoted attribute values may contain `>`, so the first `>` in the
/// slice is not necessarily the end of the tag.
fn tag_end(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut quote: Option<u8> = None;
    for (index, &byte) in bytes.iter().enumerate().skip(1) {
        match quote {
            Some(expected) if byte == expected => quote = None,
            Some(_) => {}
            None if byte == b'"' || byte == b'\'' => quote = Some(byte),
            None if byte == b'>' => return Some(index + 1),
            None => {}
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
            let end = tag_end(&text[start..])?;
            return Some(start + end);
        }
        cursor = start + 1;
    }
    None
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
) -> Option<ScannedTag<'a>> {
    let bytes = text.as_bytes();
    let mut cursor = from;
    while cursor < bytes.len() {
        let offset = match find_ci(&text[cursor..], "<") {
            Some(offset) => offset,
            None => {
                #[cfg(test)]
                math::record_scan_work(bytes.len() - cursor);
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
            let end = tag_end(&text[start..])?;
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
        let end = tag_end(&text[start..])?;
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

/// Stack position of an open `<p>` in button scope, if any.
fn open_paragraph_in_button_scope(open: &[&str]) -> Option<usize> {
    for (index, element) in open.iter().enumerate().rev() {
        if element.eq_ignore_ascii_case("p") {
            return Some(index);
        }
        if is_button_scope_boundary(element) {
            return None;
        }
    }
    None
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
    let mut from = 0usize;
    let mut open_elements: Vec<&str> = Vec::new();
    while let Some(tag) = next_html_tag(inner, from, 0, protected) {
        from = tag.end;
        if !tag.closing && closes_open_paragraph(tag.name) {
            if let Some(position) = open_paragraph_in_button_scope(&open_elements) {
                open_elements.truncate(position);
            }
        }
        if !tag.closing && tag.name.eq_ignore_ascii_case("summary") && open_elements.is_empty() {
            return Some((tag.start, tag.end));
        }
        if tag.closing {
            if let Some(position) = open_elements
                .iter()
                .rposition(|open| open.eq_ignore_ascii_case(tag.name))
            {
                open_elements.truncate(position);
            }
        } else if !tag.self_closing && !is_void_html_element(tag.name) {
            open_elements.push(tag.name);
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
    let mut from = 0usize;
    while let Some(tag) = next_html_tag(rest, from, base, protected) {
        if tag.closing && tag.name.eq_ignore_ascii_case("summary") {
            return Some((tag.start, tag.end - tag.start));
        }
        from = tag.end;
    }
    None
}

/// Byte ranges that cannot contain structural `<details>` tags: fenced,
/// indented and raw-text HTML blocks reported by the shared block scanner, plus
/// inline code spans in the remaining prose segments.
///
/// A raw-text HTML block protects only through its end marker, so a
/// `</details>` after a raw-text element that closes mid-line stays structural
/// even when preceding code lines share the protected run.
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
    let mut prose_start = 0usize;
    for range in &code_ranges {
        push_inline_code_spans(body, prose_start, range.start, &mut protected);
        prose_start = range.end;
    }
    push_inline_code_spans(body, prose_start, body.len(), &mut protected);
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
}
