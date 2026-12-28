//! `\(...\)` / `\[...\]` preprocessing and the source scanner that keeps every
//! extension out of fenced, indented and inline code and raw HTML blocks,
//! including code blocks nested in blockquotes and list items.
//!
//! `pulldown-cmark` handles `$...$` and `$$...$$` natively (with its own
//! whitespace rules that keep currency out of math). The LaTeX-style delimiters
//! are rewritten to their dollar equivalents outside code, so the parser only
//! ever sees one math syntax. The rewrite never crosses a blank line, which
//! keeps a stray `\[` from swallowing following paragraphs while streaming.

#[cfg(feature = "math")]
use crate::ir::{InlineKind, InlineSpan};
use crate::options::ParseOptions;
use crate::parser::details::{self, DetailFragment};
use std::collections::HashMap;
use std::ops::{Range, RangeInclusive};

/// Hard recursion limit for nested `<details>`; deeper nesting is passed
/// through as text so hostile input cannot exhaust the stack.
pub(crate) const MAX_DETAILS_DEPTH: u8 = 8;

// Test-only accounting for raw closer-search work, so the linear-time
// regression can assert a deterministic bound instead of relying on wall time.
#[cfg(test)]
thread_local! {
    static CLOSE_SCAN_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_scan_work() {
    CLOSE_SCAN_WORK.with(|work| work.set(0));
}

#[cfg(test)]
pub(crate) fn take_scan_work() -> usize {
    CLOSE_SCAN_WORK.with(|work| work.replace(0))
}

#[cfg(test)]
pub(crate) fn record_scan_work(bytes: usize) {
    CLOSE_SCAN_WORK.with(|work| work.set(work.get().saturating_add(bytes)));
}

// Test-only accounting for the per-line thematic-break/setext classification,
// so the deep-nesting regression can assert a deterministic bound instead of
// relying on wall time.
#[cfg(test)]
thread_local! {
    static MARKER_SCAN_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_marker_scan_work() {
    MARKER_SCAN_WORK.with(|work| work.set(0));
}

#[cfg(test)]
pub(crate) fn take_marker_scan_work() -> usize {
    MARKER_SCAN_WORK.with(|work| work.replace(0))
}

#[cfg(test)]
fn record_marker_scan_work(bytes: usize) {
    MARKER_SCAN_WORK.with(|work| work.set(work.get().saturating_add(bytes)));
}

// Test-only accounting for the details candidate scan: inline-code span
// membership checks and preceding-backslash parity scans were both quadratic
// before the FUZZ2 fixes. The regression asserts linear work at each boundary
// instead of relying on wall time.
#[cfg(test)]
thread_local! {
    static SPAN_SCAN_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BACKSLASH_RUN_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_span_scan_work() {
    SPAN_SCAN_WORK.with(|work| work.set(0));
}

#[cfg(test)]
pub(crate) fn take_span_scan_work() -> usize {
    SPAN_SCAN_WORK.with(|work| work.replace(0))
}

#[cfg(test)]
fn record_span_scan_work(spans: usize) {
    SPAN_SCAN_WORK.with(|work| work.set(work.get().saturating_add(spans)));
}

#[cfg(test)]
pub(crate) fn reset_backslash_run_work() {
    BACKSLASH_RUN_WORK.with(|work| work.set(0));
}

#[cfg(test)]
pub(crate) fn take_backslash_run_work() -> usize {
    BACKSLASH_RUN_WORK.with(|work| work.replace(0))
}

#[cfg(test)]
pub(crate) fn record_backslash_run_work(bytes: usize) {
    BACKSLASH_RUN_WORK.with(|work| work.set(work.get().saturating_add(bytes)));
}

/// Result of the source pre-pass.
pub(crate) struct Preprocessed {
    /// Rewritten source handed to `pulldown-cmark`.
    pub(crate) text: String,
    /// Extracted `<details>` fragments in placeholder order.
    pub(crate) details: Vec<DetailFragment>,
    /// Per-document namespace used for unforgeable details placeholders.
    pub(crate) placeholder_namespace: Option<String>,
    /// True when the source ends inside an unterminated fenced code block.
    pub(crate) unclosed_fence: bool,
}

/// Rewrite source-level extensions outside fenced, indented and inline code.
pub(crate) fn preprocess(source: &str, options: &ParseOptions, details_depth: u8) -> Preprocessed {
    Scanner {
        source,
        bytes: source.as_bytes(),
        options,
        details_depth,
        out: String::with_capacity(source.len() + 16),
        details: Vec::new(),
        placeholder_namespace: None,
        blocks: BlockState::default(),
        index: 0,
        line_start: 0,
        backtick_closes: next_backtick_closes(source),
        prose_region: None,
        details_closer: DetailsCloser::default(),
    }
    .run()
}

/// One open container prefix tracked while scanning source lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Container {
    Quote,
    ListItem { indent: usize },
}

/// Whether a source line belongs to a code block or may contain extensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineAction {
    /// Fenced or indented code line: copy it verbatim, never rewrite math or
    /// extract `<details>`.
    Code,
    /// Ordinary Markdown line: inline code and math rewriting still apply.
    Prose,
}

/// How a line's raw HTML opener affects block classification.
#[derive(Clone, Copy, Debug)]
enum HtmlStart {
    /// Recognize every CommonMark raw HTML block (types 1-7).
    All,
    /// Do not start a new HTML block on this line; used when the line itself
    /// holds a hoisted `<details>` opener and must not become raw HTML.
    Skip,
    /// Recognize only raw-text HTML blocks (types 1-5), whose contents are
    /// literal text rather than nested HTML elements.
    RawTextOnly,
}

/// Result of classifying one source line, including the container information
/// the math pre-pass needs to know whether the line continues the same
/// paragraph or starts a new block.
#[derive(Clone, Copy, Debug)]
struct LineAnalysis {
    action: LineAction,
    matched_containers: usize,
    lazy_continuation: bool,
}

impl LineAnalysis {
    fn analyzed(action: LineAction, matched_containers: usize) -> Self {
        Self {
            action,
            matched_containers,
            lazy_continuation: false,
        }
    }
}

/// Suffix starts in one line whose remainder is a thematic break or setext
/// underline.
///
/// `analyze_line` checks both predicates after every container marker it
/// consumes. Each predicate scans from the marker to the first character that
/// cannot belong to the construct, so checking the whole remaining line per
/// marker made a line of thousands of `- ` or `> ` markers quadratic. Both
/// predicates depend only on the suffix start, and the starts that satisfy one
/// form a contiguous range: after the last disqualifying byte, up to and
/// including the marker that supplies the required count. Compute the two
/// ranges once per line so every marker check is O(1).
struct LineSuffixes {
    thematic_break: Option<RangeInclusive<usize>>,
    setext_underline: Option<RangeInclusive<usize>>,
}

impl LineSuffixes {
    fn new(line: &str) -> Self {
        #[cfg(test)]
        record_marker_scan_work(line.len());
        let bytes = line.as_bytes();
        Self {
            thematic_break: marker_suffix_range(bytes, b"-*_", 3),
            setext_underline: marker_suffix_range(bytes, b"=-", 1),
        }
    }

    fn thematic_break_at(&self, start: usize) -> bool {
        self.thematic_break
            .as_ref()
            .is_some_and(|range| range.contains(&start))
    }

    fn setext_underline_at(&self, start: usize) -> bool {
        self.setext_underline
            .as_ref()
            .is_some_and(|range| range.contains(&start))
    }
}

/// Byte range of suffix starts for which `bytes[start..]` consists only of
/// inline whitespace and `marker`, with at least `required` markers.
fn marker_suffix_range(
    bytes: &[u8],
    allowed: &[u8],
    required: usize,
) -> Option<RangeInclusive<usize>> {
    let inline_space = |byte: u8| matches!(byte, b' ' | b'\t' | b'\r');
    let mut end = bytes.len();
    while end > 0 && inline_space(bytes[end - 1]) {
        end -= 1;
    }
    let marker = *bytes.get(end.checked_sub(1)?)?;
    if !allowed.contains(&marker) {
        return None;
    }
    let mut count = 0usize;
    let mut upper = None;
    let mut lower = 0usize;
    for position in (0..end).rev() {
        let byte = bytes[position];
        if byte == marker {
            count += 1;
            if count == required {
                upper = Some(position);
            }
        } else if inline_space(byte) {
            continue;
        } else {
            lower = position + 1;
            break;
        }
    }
    let upper = upper?;
    (lower <= upper).then_some(lower..=upper)
}

/// How an open raw HTML block ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HtmlBlockEnd {
    /// HTML block types 6 and 7 end at the next blank line.
    BlankLine,
    /// HTML block types 1-5 end on the line containing this marker.
    Contains(&'static str),
}

/// Block state tracked across lines so the source pre-pass recognizes code
/// blocks inside blockquotes and list items, as well as indented code.
#[derive(Clone, Debug, Default)]
pub(crate) struct BlockState {
    containers: Vec<Container>,
    fence: Option<(u8, usize)>,
    fence_containers: usize,
    html_block: Option<HtmlBlockEnd>,
    html_block_containers: usize,
    paragraph_open: bool,
    /// Byte offset within the line currently being analyzed through which
    /// fenced/indented code or a raw-text HTML block protects that line from
    /// structural `<details>` tags. `None` for prose.
    protection_end: Option<usize>,
}

impl BlockState {
    /// Fresh top-level block state for a standalone line scan.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Byte offset within `line` through which the line is protected from
    /// structural `<details>` tags, or `None` when the line is prose.
    ///
    /// Fenced and indented code protect the whole line. A raw-text HTML block
    /// (`<pre>`, `<script>`, comments, ...) protects only through its end
    /// marker, so a `</details>` after a raw-text element that closes mid-line
    /// remains structural even when preceding code lines share the protected
    /// run. Raw HTML block tags such as `<div>` stay prose here because a
    /// `<details>` inside them is still a real HTML element.
    pub(crate) fn details_protected_end(&mut self, line: &str) -> Option<usize> {
        if self.analyze_line(line, HtmlStart::RawTextOnly).action != LineAction::Code {
            return None;
        }
        Some(self.protection_end.unwrap_or(line.len()))
    }

    fn analyze_line(&mut self, line: &str, html_start: HtmlStart) -> LineAnalysis {
        self.protection_end = None;
        let mut cursor = LineCursor::new(line);
        let mut matched = 0usize;
        for (index, container) in self.containers.iter().enumerate() {
            let save = cursor.clone();
            let matched_container = match container {
                Container::Quote => {
                    let _ = cursor.scan_space(3);
                    if cursor.scan_blockquote_marker() {
                        true
                    } else {
                        cursor = save;
                        false
                    }
                }
                Container::ListItem { indent } => {
                    if !cursor.scan_space(*indent) && !cursor.is_at_eol() {
                        cursor = save;
                        false
                    } else {
                        true
                    }
                }
            };
            if !matched_container {
                break;
            }
            matched = index + 1;
        }
        let blank = line[cursor.pos..].trim().is_empty();
        // A non-blank line that is under-indented for one or more open
        // containers but starts with paragraph continuation text is a lazy
        // continuation: CommonMark keeps it in the open containers and
        // paragraph instead of ending them. Returning early also preserves
        // `paragraph_open` and prevents the line from being treated as a
        // setext underline or an indented code block.
        if matched < self.containers.len()
            && !blank
            && self.paragraph_open
            && !interrupts_paragraph(&line[cursor.pos..])
        {
            debug_assert!(self.fence.is_none() && self.html_block.is_none());
            return LineAnalysis {
                action: LineAction::Prose,
                matched_containers: matched,
                lazy_continuation: true,
            };
        }
        self.containers.truncate(matched);
        if self.fence.is_some() && matched < self.fence_containers {
            // The container that owned the fence ended, so the fence did too.
            self.fence = None;
            self.fence_containers = 0;
        }
        if self.html_block.is_some() && matched < self.html_block_containers {
            self.html_block = None;
            self.html_block_containers = 0;
        }

        if self.fence.is_some() {
            if !blank {
                let mut close_cursor = cursor.clone();
                let indent = close_cursor.scan_space_upto(4);
                let rest = &line[close_cursor.pos..];
                if indent < 4 && fence_closes(rest, self.fence.expect("checked above")) {
                    self.fence = None;
                    self.fence_containers = 0;
                }
            }
            self.paragraph_open = false;
            self.protection_end = Some(line.len());
            return LineAnalysis::analyzed(LineAction::Code, matched);
        }
        if let Some(html) = self.html_block {
            match html {
                HtmlBlockEnd::Contains(end) => {
                    let marker = details::find_ci(&line[cursor.pos..], end);
                    if marker.is_some() {
                        self.html_block = None;
                        self.html_block_containers = 0;
                    }
                    self.protection_end = Some(marker.map_or(line.len(), |offset| {
                        (cursor.pos + offset + end.len()).min(line.len())
                    }));
                    self.paragraph_open = false;
                    return LineAnalysis::analyzed(LineAction::Code, matched);
                }
                HtmlBlockEnd::BlankLine => {
                    if blank {
                        self.html_block = None;
                        self.html_block_containers = 0;
                        self.paragraph_open = false;
                        return LineAnalysis::analyzed(LineAction::Prose, matched);
                    }
                    self.paragraph_open = false;
                    self.protection_end = Some(line.len());
                    return LineAnalysis::analyzed(LineAction::Code, matched);
                }
            }
        }

        if blank {
            self.paragraph_open = false;
            return LineAnalysis::analyzed(LineAction::Prose, matched);
        }

        let suffixes = LineSuffixes::new(line);
        loop {
            if line[cursor.pos..].trim().is_empty() {
                break;
            }
            let save = cursor.clone();
            let outer_indent = cursor.scan_space_upto(4);
            if outer_indent >= 4 {
                cursor = save;
                break;
            }
            if suffixes.thematic_break_at(cursor.pos) {
                cursor = save;
                break;
            }
            if self.paragraph_open && suffixes.setext_underline_at(cursor.pos) {
                cursor = save;
                break;
            }
            if cursor.scan_blockquote_marker() {
                self.containers.push(Container::Quote);
                self.paragraph_open = false;
                continue;
            }
            if let Some(indent) = cursor.scan_list_marker(outer_indent) {
                self.containers.push(Container::ListItem { indent });
                self.paragraph_open = false;
                continue;
            }
            cursor = save;
            break;
        }

        if line[cursor.pos..].trim().is_empty() {
            self.paragraph_open = false;
            return LineAnalysis::analyzed(LineAction::Prose, matched);
        }
        let mut content_cursor = cursor.clone();
        let indent = content_cursor.scan_space_upto(4);
        if indent == 4 {
            if self.paragraph_open {
                // An indented code block cannot interrupt a paragraph; these
                // lines are lazy paragraph continuations.
                return LineAnalysis::analyzed(LineAction::Prose, matched);
            }
            self.paragraph_open = false;
            self.protection_end = Some(line.len());
            return LineAnalysis::analyzed(LineAction::Code, matched);
        }
        cursor = content_cursor;
        let rest = &line[cursor.pos..];
        let html = match html_start {
            HtmlStart::Skip => None,
            HtmlStart::All => html_block_start(rest, self.paragraph_open),
            HtmlStart::RawTextOnly => rest.strip_prefix('<').and_then(html_block_type_1_to_5),
        };
        if let Some(html) = html {
            let end_offset = match html {
                HtmlBlockEnd::Contains(end) => details::find_ci(rest, end)
                    .map(|offset| (cursor.pos + offset + end.len()).min(line.len())),
                HtmlBlockEnd::BlankLine => None,
            };
            if end_offset.is_none() {
                self.html_block = Some(html);
                self.html_block_containers = self.containers.len();
            }
            self.paragraph_open = false;
            self.protection_end = Some(end_offset.unwrap_or(line.len()));
            return LineAnalysis::analyzed(LineAction::Code, matched);
        }
        if let Some(open) = fence_opens(rest) {
            self.fence = Some(open);
            self.fence_containers = self.containers.len();
            self.paragraph_open = false;
            self.protection_end = Some(line.len());
            return LineAnalysis::analyzed(LineAction::Code, matched);
        }
        let content = rest.trim_start_matches(' ').trim_end_matches('\r');
        let setext = self.paragraph_open && is_setext_underline(content);
        self.paragraph_open = !content.is_empty()
            && !is_atx_heading(content)
            && !is_thematic_break(content)
            && !setext;
        LineAnalysis::analyzed(LineAction::Prose, matched)
    }

    /// Details placeholders are emitted at the top level; any container the
    /// current line opened is replaced by that placeholder.
    fn reset_for_hoisted_details(&mut self) {
        self.containers.clear();
        self.fence = None;
        self.fence_containers = 0;
        self.html_block = None;
        self.html_block_containers = 0;
        self.paragraph_open = false;
    }
}

/// A cursor over the initial portion of one line that mirrors CommonMark's
/// four-column tab expansion for container prefixes and indentation.
#[derive(Clone)]
struct LineCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
    tab_start: usize,
    spaces_remaining: usize,
}

impl<'a> LineCursor<'a> {
    fn new(line: &'a str) -> Self {
        Self {
            bytes: line.as_bytes(),
            pos: 0,
            tab_start: 0,
            spaces_remaining: 0,
        }
    }

    fn is_at_eol(&self) -> bool {
        self.bytes
            .get(self.pos)
            .is_none_or(|byte| *byte == b'\r' || *byte == b'\n')
    }

    fn scan_ch(&mut self, byte: u8) -> bool {
        if self.bytes.get(self.pos) == Some(&byte) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn scan_space(&mut self, n_space: usize) -> bool {
        self.scan_space_inner(n_space) == 0
    }

    fn scan_space_upto(&mut self, n_space: usize) -> usize {
        n_space - self.scan_space_inner(n_space)
    }

    /// Consume up to `n_space` columns, returning the unmet remainder.
    fn scan_space_inner(&mut self, mut n_space: usize) -> usize {
        let from_remaining = self.spaces_remaining.min(n_space);
        self.spaces_remaining -= from_remaining;
        n_space -= from_remaining;

        while n_space > 0 && self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' => {
                    self.pos += 1;
                    n_space -= 1;
                }
                b'\t' => {
                    let spaces = 4 - (self.pos - self.tab_start) % 4;
                    self.pos += 1;
                    self.tab_start = self.pos;
                    let taken = spaces.min(n_space);
                    n_space -= taken;
                    self.spaces_remaining = spaces - taken;
                }
                _ => break,
            }
        }
        n_space
    }

    fn scan_blockquote_marker(&mut self) -> bool {
        if self.scan_ch(b'>') {
            let _ = self.scan_space(1);
            true
        } else {
            false
        }
    }

    /// Parse a list marker at the cursor, returning the content indentation
    /// needed for continuation lines.
    fn scan_list_marker(&mut self, outer_indent: usize) -> Option<usize> {
        let save = self.clone();
        let first = *self.bytes.get(self.pos)?;
        let initial_indent = if matches!(first, b'-' | b'+' | b'*') {
            self.pos += 1;
            if !self.scan_space(1) && !self.is_at_eol() {
                *self = save;
                return None;
            }
            outer_indent + 2
        } else if first.is_ascii_digit() {
            let start = self.pos;
            let mut digits = 0usize;
            while digits < 9
                && self
                    .bytes
                    .get(self.pos)
                    .is_some_and(|byte| byte.is_ascii_digit())
            {
                self.pos += 1;
                digits += 1;
            }
            if digits == 0 || !matches!(self.bytes.get(self.pos), Some(b'.' | b')')) {
                *self = save;
                return None;
            }
            self.pos += 1;
            let indent = outer_indent + 1 + (self.pos - start);
            if !self.scan_space(1) && !self.is_at_eol() {
                *self = save;
                return None;
            }
            indent
        } else {
            return None;
        };

        let after_one_space = self.clone();
        if self.bytes[self.pos..]
            .iter()
            .all(|byte| matches!(byte, b' ' | b'\t' | b'\r'))
        {
            return Some(initial_indent);
        }
        let post_indent = self.scan_space_upto(4);
        if post_indent < 4 {
            Some(initial_indent + post_indent)
        } else {
            *self = after_one_space;
            Some(initial_indent)
        }
    }
}

/// Whether `content` (at the cursor after any matched container prefixes)
/// opens a block that can interrupt an open paragraph. Indented code cannot,
/// and a bare setext underline at under-indentation is a lazy paragraph
/// continuation, so neither counts here.
fn interrupts_paragraph(content: &str) -> bool {
    let mut cursor = LineCursor::new(content);
    let indent = cursor.scan_space_upto(4);
    if indent >= 4 {
        return false;
    }
    let rest = &content[cursor.pos..];
    is_atx_heading(rest)
        || is_thematic_break(rest)
        || rest.starts_with('>')
        || fence_opens(rest).is_some()
        || html_block_start(rest, true).is_some()
        || starts_footnote_definition(rest)
        || starts_list_marker(rest)
}

fn is_atx_heading(content: &str) -> bool {
    let bytes = content.as_bytes();
    let mut hashes = 0usize;
    while hashes < bytes.len() && hashes < 6 && bytes[hashes] == b'#' {
        hashes += 1;
    }
    hashes > 0
        && (hashes == bytes.len()
            || bytes
                .get(hashes)
                .is_some_and(|byte| *byte == b' ' || *byte == b'\t'))
}

fn is_thematic_break(content: &str) -> bool {
    #[cfg(test)]
    record_marker_scan_work(content.len());
    let mut marker = None;
    let mut count = 0usize;
    for byte in content.bytes() {
        match byte {
            b' ' | b'\t' | b'\r' => {}
            b'-' | b'*' | b'_' => {
                if marker.is_some_and(|existing| existing != byte) {
                    return false;
                }
                marker = Some(byte);
                count += 1;
            }
            _ => return false,
        }
    }
    marker.is_some() && count >= 3
}

fn is_setext_underline(content: &str) -> bool {
    #[cfg(test)]
    record_marker_scan_work(content.len());
    let mut marker = None;
    let mut count = 0usize;
    for byte in content.bytes() {
        match byte {
            b' ' | b'\t' | b'\r' => {}
            b'=' | b'-' => {
                if marker.is_some_and(|existing| existing != byte) {
                    return false;
                }
                marker = Some(byte);
                count += 1;
            }
            _ => return false,
        }
    }
    marker.is_some() && count >= 1
}

/// Safe closer positions for the current prose region, computed once per
/// paragraph/block so repeated unmatched delimiters never rescan the document.
#[derive(Debug)]
struct ProseRegion {
    /// The caller's search limit (`source.len()` or a details prefix end).
    end_limit: usize,
    /// End of the prose block/paragraph that contains the opener.
    region_end: usize,
    paren_closers: Vec<usize>,
    bracket_closers: Vec<usize>,
}

struct Scanner<'a> {
    source: &'a str,
    bytes: &'a [u8],
    options: &'a ParseOptions,
    details_depth: u8,
    out: String,
    details: Vec<DetailFragment>,
    placeholder_namespace: Option<String>,
    blocks: BlockState,
    index: usize,
    line_start: usize,
    /// Immediate next same-length backtick run per opening run, computed in one
    /// linear pass so unmatched inline-code runs never rescan the rest.
    backtick_closes: HashMap<usize, usize>,
    /// Cached closer positions for the current prose paragraph/block.
    prose_region: Option<ProseRegion>,
    /// Monotone memo over literal `</details` occurrences.
    details_closer: DetailsCloser,
}

/// Monotone memo for the next literal, case-insensitive `</details` occurrence.
///
/// Every structural closing tag contains this literal substring, so when the
/// rest of the source does not, the pre-pass can skip the full candidate
/// extraction for an unclosed `<details>` instead of rescanning the tail once
/// per candidate. Queries must move forward (the scanner only emits candidates
/// in source order) so one linear pass covers every candidate.
#[derive(Default)]
struct DetailsCloser {
    /// `None` before the first query; `Some(Some(position))` for the next
    /// occurrence at or after `resolved_from`; `Some(None)` when none remains.
    next: Option<Option<usize>>,
    /// Greatest position queried so far.
    resolved_from: usize,
    /// Lazy single-pass balanced `<details>` match table, built only when a
    /// candidate actually sits before a literal `</details`.
    index: Option<details::CloseIndex>,
}

impl DetailsCloser {
    /// Whether `source` contains a case-insensitive literal `</details` at or
    /// after `from`.
    fn exists_at_or_after(&mut self, source: &str, from: usize) -> bool {
        const NEEDLE: &str = "</details";
        debug_assert!(
            from >= self.resolved_from,
            "details candidates are resolved in source order"
        );
        self.resolved_from = from;
        let mut next = match self.next {
            Some(next) => next,
            None => {
                #[cfg(test)]
                record_scan_work(source.len());
                let first = details::find_ci(source, NEEDLE);
                self.next = Some(first);
                first
            }
        };
        loop {
            match next {
                Some(position) if position >= from => {
                    self.next = Some(next);
                    let index = self
                        .index
                        .get_or_insert_with(|| details::CloseIndex::build(source));
                    return index.has_match(from);
                }
                Some(position) => {
                    let search_start = position + 1;
                    let found = details::find_ci(&source[search_start..], NEEDLE)
                        .map(|offset| search_start + offset);
                    #[cfg(test)]
                    record_scan_work(match found {
                        Some(found) => found - search_start + NEEDLE.len(),
                        None => source.len() - search_start,
                    });
                    self.next = Some(found);
                    next = found;
                }
                None => return false,
            }
        }
    }

    /// Extract the candidate at `start` using the lazily built index.
    ///
    /// Callers must have confirmed [`Self::exists_at_or_after`] for this
    /// position first, so the index is present.
    fn extract(&self, source: &str, start: usize) -> Option<(usize, details::DetailFragment)> {
        let index = self.index.as_ref()?;
        details::extract_indexed(source, start, index)
    }
}

impl Scanner<'_> {
    fn run(mut self) -> Preprocessed {
        while self.index < self.bytes.len() {
            if self.index == self.line_start && self.scan_line_start() {
                continue;
            }
            let byte = self.bytes[self.index];
            if byte == b'`' {
                self.copy_inline_code(self.bytes.len());
                continue;
            }
            #[cfg(feature = "math")]
            if self.options.enable_math
                && byte == b'\\'
                && self.rewrite_latex_delimiter(self.bytes.len(), true)
            {
                continue;
            }
            if byte == b'\n' {
                self.out.push('\n');
                self.index += 1;
                self.line_start = self.index;
                continue;
            }
            let character = self.source[self.index..]
                .chars()
                .next()
                .expect("index always sits on a char boundary");
            self.out.push(character);
            self.index += character.len_utf8();
        }
        let unclosed_fence = self.blocks.fence.is_some();
        Preprocessed {
            text: self.out,
            details: self.details,
            placeholder_namespace: self.placeholder_namespace,
            unclosed_fence,
        }
    }

    /// Handle code lines and `<details>` blocks that start a line; returns
    /// true when the whole line (or block) was consumed.
    fn scan_line_start(&mut self) -> bool {
        let end_of_line = self.line_end();
        let line = &self.source[self.index..end_of_line];
        let details_offset =
            if self.options.enable_details && self.details_depth < MAX_DETAILS_DEPTH {
                details_start(self.source, line, self.index)
            } else {
                None
            };
        let before_details = details_offset.map(|_| self.blocks.clone());
        let mut analysis = self.blocks.analyze_line(
            line,
            if details_offset.is_some() {
                HtmlStart::Skip
            } else {
                HtmlStart::All
            },
        );
        let mut action = analysis.action;
        if let Some(offset) = details_offset {
            // `details_start` only sees the line's own prefix. A line that
            // continues an open blockquote or list item (including a lazy
            // continuation) is still nested in that container after
            // `analyze_line` retains it, so its `<details>` must stay literal
            // raw HTML in place instead of being hoisted to the root.
            let start = self.index + offset;
            // The prose before a hoisted block is its own paragraph; measure it
            // before the mutable closer cursor borrows the scanner.
            let prefix_text = line[..offset].trim_end_matches([' ', '\t']);
            let prefix_len = prefix_text.len();
            // A prefix that would open a fenced code block once it sits on its
            // own line cannot be separated from the placeholder: the fence
            // would swallow the placeholder and leak its internal marker as
            // code. (The full line was not a fence because the `<details>` tag
            // after it added backticks to the info string.) Leave the line as
            // text instead of hoisting in that case.
            let prefix_opens_fence = fence_opens(prefix_text).is_some();
            if action != LineAction::Code
                && !prefix_opens_fence
                && self.blocks.containers.is_empty()
                && self.details_closer.exists_at_or_after(self.source, start)
            {
                if let Some((end, fragment)) = self.details_closer.extract(self.source, start) {
                    let prefix_end = self.index + prefix_len;
                    if prefix_end > self.index {
                        // The prose before a hoisted block is its own
                        // paragraph, so it takes the same inline pre-pass as
                        // any other line: inline code stays verbatim and LaTeX
                        // delimiters become math instead of being copied raw.
                        self.copy_inline_prefix(prefix_end);
                    }
                    // A blank line separates the placeholder fence from any
                    // preceding line: a bare inline HTML tag prefix (`<b>`,
                    // `</script>`) or the previous line ending in an HTML block
                    // would otherwise swallow the fence and render the
                    // internal `__smkd_details_…` marker as visible text.
                    if !self.out.is_empty() {
                        if !self.out.ends_with('\n') {
                            self.out.push('\n');
                        }
                        if !self.out.ends_with("\n\n") {
                            self.out.push('\n');
                        }
                    }
                    let index = self.details.len();
                    let namespace = match &self.placeholder_namespace {
                        Some(namespace) => namespace.clone(),
                        None => {
                            let namespace = details::placeholder_namespace(self.source);
                            self.placeholder_namespace = Some(namespace.clone());
                            namespace
                        }
                    };
                    self.details.push(fragment);
                    let placeholder = details::placeholder_fence(&namespace, index);
                    self.out.push_str(&placeholder);
                    self.index = end;
                    self.line_start = usize::MAX;
                    self.blocks.reset_for_hoisted_details();
                    return true;
                }
            }
            // The details tag was not extractable (for example it is unclosed
            // or is already code): restore the state and analyze it normally
            // so the line can start a raw HTML block.
            self.blocks = before_details.expect("details candidate saved state");
            let line = &self.source[self.index..end_of_line];
            analysis = self.blocks.analyze_line(line, HtmlStart::All);
            action = analysis.action;
        }
        // An empty line sits directly on its newline: there is no line text to
        // consume. Returning `true` here would make no progress (index stays on
        // the newline and `line_start` never moves), so let `run` copy the
        // newline instead. This is the only no-progress case in this function;
        // the code and details branches below always advance `index`.
        if end_of_line == self.index {
            return false;
        }
        if action == LineAction::Code {
            self.out.push_str(line);
            self.index = end_of_line;
            return true;
        }
        false
    }

    fn line_end(&self) -> usize {
        match self.bytes[self.index..]
            .iter()
            .position(|&byte| byte == b'\n')
        {
            Some(offset) => self.index + offset,
            None => self.bytes.len(),
        }
    }

    /// Copy an inline code span starting at the cursor verbatim, searching for
    /// the closing backtick run no further than `end`.
    fn copy_inline_code(&mut self, end: usize) {
        let start = self.index;
        let run = run_length(&self.bytes[start..], b'`');
        if let Some(&close_end) = self.backtick_closes.get(&start) {
            if close_end <= end {
                self.out.push_str(&self.source[start..close_end]);
                self.index = close_end;
                return;
            }
        }
        self.out.push_str(&self.source[start..start + run]);
        self.index = start + run;
    }

    /// Copy `source[self.index..end]` as inline prose: inline code spans stay
    /// verbatim and LaTeX delimiters are rewritten. Every lookahead is bounded
    /// to `end` so a prefix cannot pair with source beyond the extracted block.
    fn copy_inline_prefix(&mut self, end: usize) {
        while self.index < end {
            let byte = self.bytes[self.index];
            if byte == b'`' {
                self.copy_inline_code(end);
                continue;
            }
            #[cfg(feature = "math")]
            if self.options.enable_math && byte == b'\\' && self.rewrite_latex_delimiter(end, false)
            {
                continue;
            }
            let character = self.source[self.index..]
                .chars()
                .next()
                .expect("index always sits on a char boundary");
            self.out.push(character);
            self.index += character.len_utf8();
        }
    }

    #[cfg(feature = "math")]
    fn rewrite_latex_delimiter(&mut self, end: usize, allow_unclosed_display: bool) -> bool {
        let index = self.index;
        let Some(&next) = self.bytes.get(index + 1) else {
            return false;
        };
        // Only `\(` and `\[` can start math. Check that before counting the
        // preceding backslash run: counting it for every backslash made a long
        // run of backslashes quadratic while almost none of its bytes could
        // ever start a delimiter.
        if !matches!(next, b'(' | b'[') {
            return false;
        }
        if escaped_by_backslash_run(self.bytes, index) {
            // An escaped backslash: `\\(` is literal text.
            return false;
        }
        match next {
            b'(' => {
                let Some(close) = self.find_close("\\)", end) else {
                    return false;
                };
                let inner = self.source[index + 2..close].trim();
                if inner.is_empty() {
                    return false;
                }
                self.out.push('$');
                self.out.push_str(inner);
                self.out.push('$');
                self.index = close + 2;
                true
            }
            b'[' => match self.find_close("\\]", end) {
                Some(close) => {
                    let inner = self.source[index + 2..close].trim();
                    if inner.is_empty() {
                        return false;
                    }
                    self.out.push_str("$$");
                    self.out.push_str(inner);
                    self.out.push_str("$$");
                    self.index = close + 2;
                    true
                }
                None => {
                    // A trailing `\[` while streaming is an open display math
                    // block: leave an open `$$` for the parser to mark as
                    // `is_closed = false`. Anywhere else the backslash-bracket
                    // stays literal text so following blocks survive.
                    let trailing = self
                        .prose_region
                        .as_ref()
                        .is_some_and(|region| region.end_limit == end && region.region_end == end);
                    if allow_unclosed_display && self.options.streaming && trailing {
                        self.out.push_str("$$");
                        self.index += 2;
                        true
                    } else {
                        false
                    }
                }
            },
            _ => false,
        }
    }

    #[cfg(feature = "math")]
    fn find_close(&mut self, needle: &str, end: usize) -> Option<usize> {
        let from = self.index + 2;
        if from > end {
            return None;
        }
        let reusable = self
            .prose_region
            .as_ref()
            .is_some_and(|region| region.end_limit == end && from < region.region_end);
        if !reusable {
            let region_end = if end < self.bytes.len() {
                end
            } else {
                self.prose_region_end()
            };
            let (paren_closers, bracket_closers) = self.scan_safe_closers(from, region_end);
            self.prose_region = Some(ProseRegion {
                end_limit: end,
                region_end,
                paren_closers,
                bracket_closers,
            });
        }
        let region = self.prose_region.as_ref()?;
        let closers = if needle == "\\)" {
            &region.paren_closers
        } else {
            &region.bracket_closers
        };
        let position = closers.partition_point(|&closer| closer < from);
        closers.get(position).copied()
    }

    #[cfg(feature = "math")]
    fn scan_safe_closers(&self, from: usize, end: usize) -> (Vec<usize>, Vec<usize>) {
        let mut paren = Vec::new();
        let mut bracket = Vec::new();
        let mut index = from;
        while index < end {
            #[cfg(test)]
            record_scan_work(1);
            match self.bytes[index] {
                b'`' => {
                    let run = run_length(&self.bytes[index..end], b'`');
                    if let Some(&close_end) = self.backtick_closes.get(&index) {
                        if close_end <= end {
                            #[cfg(test)]
                            record_scan_work(close_end - index);
                            index = close_end;
                            continue;
                        }
                    }
                    index += run;
                }
                b'\\' => {
                    // A delimiter backslash closes only when it is not part of
                    // a longer escaped/line-break run. `\\)` is `\\` followed
                    // by a literal `)`, while `\\\)` ends with a real `\)`.
                    let mut run_end = index;
                    while run_end < end && self.bytes[run_end] == b'\\' {
                        run_end += 1;
                    }
                    let run = run_end - index;
                    #[cfg(test)]
                    record_scan_work(run.saturating_sub(1));
                    if run % 2 == 1 && run_end < end {
                        match self.bytes[run_end] {
                            b')' => paren.push(run_end - 1),
                            b']' => bracket.push(run_end - 1),
                            _ => {}
                        }
                    }
                    index = run_end;
                }
                _ => {
                    let character = self.source[index..]
                        .chars()
                        .next()
                        .expect("index always sits on a char boundary");
                    index += character.len_utf8();
                }
            }
        }
        (paren, bracket)
    }

    /// End of the prose block/paragraph that contains the current position.
    ///
    /// A closer is only usable while the following lines continue the same
    /// paragraph and containers. Blank lines, new containers, headings, fences,
    /// indented code and raw HTML blocks all end the region.
    #[cfg(feature = "math")]
    fn prose_region_end(&self) -> usize {
        let line_end = self.line_end();
        if !self.blocks.paragraph_open {
            return line_end;
        }
        let mut blocks = self.blocks.clone();
        let mut next = if line_end < self.source.len() {
            line_end + 1
        } else {
            return self.source.len();
        };
        loop {
            let end = self.source[next..]
                .find('\n')
                .map_or(self.source.len(), |offset| next + offset);
            let line = &self.source[next..end];
            #[cfg(test)]
            record_scan_work(line.len());
            if line.trim().is_empty() {
                return next;
            }
            let before = blocks.clone();
            let analysis = blocks.analyze_line(line, HtmlStart::All);
            if analysis.action == LineAction::Code
                || (!analysis.lazy_continuation
                    && analysis.matched_containers < before.containers.len())
                || blocks.containers.len() > before.containers.len()
                || !blocks.paragraph_open
            {
                return next;
            }
            if end == self.source.len() {
                return self.source.len();
            }
            next = end + 1;
        }
    }
}

fn run_length(bytes: &[u8], byte: u8) -> usize {
    bytes
        .iter()
        .take_while(|&&candidate| candidate == byte)
        .count()
}

/// The number of consecutive backslashes ending immediately before `index`.
fn preceding_backslashes(bytes: &[u8], index: usize) -> usize {
    let mut start = index;
    while start > 0 && bytes[start - 1] == b'\\' {
        start -= 1;
    }
    #[cfg(test)]
    record_backslash_run_work(index - start);
    index - start
}

/// Whether the backslash at `index` is preceded by an odd number of
/// backslashes. Two backslashes are one escaped backslash (or a TeX line
/// break), so only an odd run leaves this backslash as a delimiter.
fn escaped_by_backslash_run(bytes: &[u8], index: usize) -> bool {
    preceding_backslashes(bytes, index) % 2 == 1
}

/// For every backtick run in `source`, the end offset of the next run of the
/// same length, if any. The forward scanner only ever needs that immediate
/// successor, so one reverse pass removes the repeated suffix scans.
fn next_backtick_closes(source: &str) -> HashMap<usize, usize> {
    let bytes = source.as_bytes();
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'`' {
            let run = run_length(&bytes[index..], b'`');
            runs.push((index, run));
            index += run;
        } else {
            index += 1;
        }
    }
    let mut next_same: Vec<Option<usize>> = vec![None; runs.len()];
    let mut latest: HashMap<usize, usize> = HashMap::new();
    for index in (0..runs.len()).rev() {
        next_same[index] = latest.get(&runs[index].1).copied();
        latest.insert(runs[index].1, index);
    }
    let mut closes = HashMap::with_capacity(runs.len());
    for (index, &(start, _)) in runs.iter().enumerate() {
        if let Some(close) = next_same[index] {
            closes.insert(start, runs[close].0 + runs[close].1);
        }
    }
    closes
}

/// Offset of a block-level `<details` opening tag in `line`, if any.
///
/// `line` starts at `line_start` in `source`; that context lets the inline-code
/// check follow a span that opens on this line and closes on a later one.
fn details_start(source: &str, line: &str, line_start: usize) -> Option<usize> {
    let offset = find_open_tag_outside_inline_code(source, line, line_start)?;
    let prefix = &line[..offset];
    let mut indent = 0usize;
    for byte in prefix.bytes() {
        match byte {
            b' ' => indent += 1,
            b'\t' => indent += 4 - (indent % 4),
            _ => break,
        }
    }
    if indent > 3 {
        return None;
    }
    // A tag after a container marker belongs to that container and must not
    // be hoisted to the document root. A tag after inline prose is still
    // extracted, but the pre-pass emits the prose as its own block first.
    let after_indent = prefix.trim_start_matches(' ');
    if after_indent.starts_with('>')
        || starts_list_marker(after_indent)
        || starts_footnote_definition(after_indent)
    {
        return None;
    }
    // Raw HTML that starts on this line before the tag (for example
    // `<div> text <details>`) makes the tag part of that raw HTML block, not a
    // hoistable top-level details block. Type 7 cannot interrupt a paragraph,
    // so only block types 1-6 stop extraction here.
    if !after_indent.is_empty() && html_block_start(after_indent, true).is_some() {
        return None;
    }
    Some(offset)
}

/// Whether `position` lies inside one of the sorted, non-overlapping spans.
///
/// Inline-code spans are produced in ascending order and never overlap, so
/// their end offsets are sorted too and a binary search resolves membership
/// without walking every span before `position`.
fn span_contains(spans: &[Range<usize>], position: usize) -> bool {
    #[cfg(test)]
    record_span_scan_work(1);
    let index = spans.partition_point(|span| span.end <= position);
    spans.get(index).is_some_and(|span| span.start <= position)
}

/// Offset of a `<details` opening tag in `line` that is not inside an inline
/// code span.
///
/// Inline code is literal text for pulldown-cmark, so a tag that only appears
/// inside backticks must never hoist that code's content into a block.
fn find_open_tag_outside_inline_code(source: &str, line: &str, line_start: usize) -> Option<usize> {
    details::find_open_tag(line)?;
    let (line_spans, cross_line_open) = scan_inline_code(line);
    let mut window_spans: Option<Vec<Range<usize>>> = None;
    let mut from = 0usize;
    while let Some(found) = details::find_open_tag(&line[from..]) {
        let position = from + found;
        let inside = if span_contains(&line_spans, position) {
            true
        } else if cross_line_open.is_some_and(|start| start < position) {
            // The tag follows an opener that no run on this line closes, so the
            // span may continue on the next lines. Inline code never crosses a
            // blank line, so the paragraph window resolves it.
            let spans = window_spans.get_or_insert_with(|| {
                let window = &source[line_start..paragraph_end(source, line_start)];
                inline_code_spans(window)
            });
            span_contains(spans, position)
        } else {
            false
        };
        if !inside {
            return Some(position);
        }
        from = position + 1;
    }
    None
}

/// End of the paragraph that starts at `start`: the offset of the next blank
/// line, or the end of the source.
fn paragraph_end(source: &str, start: usize) -> usize {
    let mut cursor = start;
    while let Some(offset) = source[cursor..].find('\n') {
        let next = cursor + offset + 1;
        if next >= source.len() {
            return source.len();
        }
        let next_line_end = source[next..]
            .find('\n')
            .map_or(source.len(), |offset| next + offset);
        if source[next..next_line_end].trim().is_empty() {
            return next;
        }
        cursor = next;
    }
    source.len()
}

/// Byte ranges of the inline code spans in `text`.
pub(crate) fn inline_code_spans(text: &str) -> Vec<Range<usize>> {
    scan_inline_code(text).0
}

/// Inline code spans in `text`, plus the offset of the first backtick run that
/// no later run in `text` closes (its span may continue on a following line).
///
/// A backtick run opens a code span only when a later run of exactly the same
/// length closes it (CommonMark); an unmatched run is literal text.
fn scan_inline_code(text: &str) -> (Vec<Range<usize>>, Option<usize>) {
    let bytes = text.as_bytes();
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'`' {
            let run = run_length(&bytes[index..], b'`');
            runs.push((index, run));
            index += run;
        } else {
            index += 1;
        }
    }
    let mut next_same: Vec<Option<usize>> = vec![None; runs.len()];
    let mut latest: HashMap<usize, usize> = HashMap::new();
    for index in (0..runs.len()).rev() {
        next_same[index] = latest.get(&runs[index].1).copied();
        latest.insert(runs[index].1, index);
    }
    let mut spans = Vec::new();
    let mut unmatched = None;
    let mut index = 0usize;
    while index < runs.len() {
        match next_same[index] {
            Some(close) => {
                let start = runs[index].0;
                let end = runs[close].0 + runs[close].1;
                spans.push(start..end);
                index = close + 1;
            }
            None => {
                unmatched.get_or_insert(runs[index].0);
                index += 1;
            }
        }
    }
    (spans, unmatched)
}

fn starts_list_marker(text: &str) -> bool {
    let bytes = text.as_bytes();
    match bytes.first() {
        Some(b'-' | b'+' | b'*') => bytes
            .get(1)
            .is_some_and(|byte| *byte == b' ' || *byte == b'\t'),
        Some(b'0'..=b'9') => {
            let mut index = 1;
            while index < bytes.len() && index < 10 && bytes[index].is_ascii_digit() {
                index += 1;
            }
            matches!(bytes.get(index), Some(b'.' | b')'))
                && bytes
                    .get(index + 1)
                    .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
        }
        _ => false,
    }
}

fn starts_footnote_definition(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("[^") else {
        return false;
    };
    let Some(close) = rest.find("]:") else {
        return false;
    };
    close > 0
        && rest
            .as_bytes()
            .get(close + 2)
            .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
}

fn fence_opens(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start_matches(' ');
    let indent = line.len() - trimmed.len();
    if indent > 3 {
        return None;
    }
    let marker = *trimmed.as_bytes().first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let count = run_length(trimmed.as_bytes(), marker);
    if count < 3 {
        return None;
    }
    let info = &trimmed[count..];
    if marker == b'`' && info.contains('`') {
        return None;
    }
    Some((marker, count))
}

fn fence_closes(line: &str, (marker, count): (u8, usize)) -> bool {
    let trimmed = line.trim_start_matches(' ');
    let indent = line.len() - trimmed.len();
    if indent > 3 {
        return false;
    }
    let run = run_length(trimmed.as_bytes(), marker);
    run >= count && trimmed[run..].trim().is_empty()
}

/// HTML block tags from CommonMark's block-start condition 6.
const HTML_BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "aside",
    "base",
    "basefont",
    "blockquote",
    "body",
    "caption",
    "center",
    "col",
    "colgroup",
    "dd",
    "details",
    "dialog",
    "dir",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "frame",
    "frameset",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hr",
    "html",
    "iframe",
    "legend",
    "li",
    "link",
    "main",
    "menu",
    "menuitem",
    "nav",
    "noframes",
    "ol",
    "optgroup",
    "option",
    "p",
    "param",
    "search",
    "section",
    "summary",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "title",
    "tr",
    "track",
    "ul",
];

/// Whether `content` (starting at the first non-indent byte) opens a raw HTML
/// block, and how that block ends.
fn html_block_start(content: &str, paragraph_open: bool) -> Option<HtmlBlockEnd> {
    let content = content.trim_end_matches('\r');
    let after_lt = content.strip_prefix('<')?;
    if let Some(html) = html_block_type_1_to_5(after_lt) {
        return Some(html);
    }
    if starts_html_block_type_6(after_lt) {
        return Some(HtmlBlockEnd::BlankLine);
    }
    if !paragraph_open && is_complete_html_tag_line(content) {
        return Some(HtmlBlockEnd::BlankLine);
    }
    None
}

fn html_block_type_1_to_5(after_lt: &str) -> Option<HtmlBlockEnd> {
    details::raw_html_construct_after_lt(after_lt)
        .map(|construct| HtmlBlockEnd::Contains(construct.end_marker()))
}

fn starts_html_block_type_6(after_lt: &str) -> bool {
    let body = after_lt.strip_prefix('/').unwrap_or(after_lt);
    let name_len = body
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric())
        .count();
    if name_len == 0 {
        return false;
    }
    let name = &body[..name_len];
    if !HTML_BLOCK_TAGS
        .iter()
        .any(|tag| tag.eq_ignore_ascii_case(name))
    {
        return false;
    }
    let tail = &body[name_len..];
    tail.is_empty()
        || tail.starts_with('>')
        || tail.starts_with("/>")
        || tail
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_whitespace())
}

/// Type 7: a line that is only a complete open or closing HTML tag.
fn is_complete_html_tag_line(content: &str) -> bool {
    let trimmed = content.trim_end();
    if !trimmed.starts_with('<') {
        return false;
    }
    let mut parser = HtmlTagParser {
        bytes: trimmed.as_bytes(),
        pos: 1,
    };
    if parser.scan_ch(b'/') {
        if !parser.scan_name() || !parser.scan_optional_space() {
            return false;
        }
        return parser.scan_ch(b'>') && parser.pos == parser.bytes.len();
    }
    if !parser.scan_name() {
        return false;
    }
    loop {
        let had_space = parser.scan_optional_space();
        if parser.scan_ch(b'>') {
            return parser.pos == parser.bytes.len();
        }
        if parser.scan_ch(b'/') {
            return parser.scan_ch(b'>') && parser.pos == parser.bytes.len();
        }
        if !had_space || !parser.scan_attribute() {
            return false;
        }
    }
}

struct HtmlTagParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl HtmlTagParser<'_> {
    fn scan_ch(&mut self, byte: u8) -> bool {
        if self.bytes.get(self.pos) == Some(&byte) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn scan_optional_space(&mut self) -> bool {
        let start = self.pos;
        while self
            .bytes
            .get(self.pos)
            .is_some_and(|byte| byte.is_ascii_whitespace() && *byte != b'\n')
        {
            self.pos += 1;
        }
        self.pos > start
    }

    fn scan_name(&mut self) -> bool {
        let start = self.pos;
        if !self
            .bytes
            .get(self.pos)
            .is_some_and(|byte| byte.is_ascii_alphabetic())
        {
            return false;
        }
        self.pos += 1;
        while self
            .bytes
            .get(self.pos)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        {
            self.pos += 1;
        }
        self.pos > start
    }

    fn scan_attribute(&mut self) -> bool {
        if !self.scan_attribute_name() {
            return false;
        }
        let save = self.pos;
        self.scan_optional_space();
        if !self.scan_ch(b'=') {
            self.pos = save;
            return true;
        }
        self.scan_optional_space();
        match self.bytes.get(self.pos).copied() {
            Some(quote @ (b'"' | b'\'')) => {
                self.pos += 1;
                while let Some(byte) = self.bytes.get(self.pos).copied() {
                    self.pos += 1;
                    if byte == quote {
                        return true;
                    }
                }
                false
            }
            Some(_) => {
                let start = self.pos;
                while self.bytes.get(self.pos).is_some_and(|byte| {
                    !byte.is_ascii_whitespace() && !matches!(byte, b'=' | b'<' | b'>' | b'`')
                }) {
                    self.pos += 1;
                }
                self.pos > start
            }
            None => false,
        }
    }

    fn scan_attribute_name(&mut self) -> bool {
        let start = self.pos;
        if !self
            .bytes
            .get(self.pos)
            .is_some_and(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'_' | b':'))
        {
            return false;
        }
        self.pos += 1;
        while self.bytes.get(self.pos).is_some_and(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-')
        }) {
            self.pos += 1;
        }
        self.pos > start
    }
}

/// Split a trailing unterminated `$$` out of the document's last paragraph.
///
/// Returns the prefix spans (still a paragraph) and the open formula source.
#[cfg(feature = "math")]
pub(crate) fn split_trailing_unclosed_math(
    inlines: &[InlineSpan],
    raw_dollars: &[bool],
) -> Option<(Vec<InlineSpan>, String)> {
    debug_assert_eq!(inlines.len(), raw_dollars.len());
    // pulldown-cmark emits each unpaired raw `$` as its own text event. Only
    // two adjacent unescaped single-dollar events form an actual display
    // opener; escaped, entity or linked dollars must stay literal text.
    let opener = inlines.windows(2).enumerate().find_map(|(index, pair)| {
        (is_raw_dollar_span(&pair[0], raw_dollars[index])
            && is_raw_dollar_span(&pair[1], raw_dollars[index + 1]))
        .then_some(index)
    })?;
    let prefix = inlines[..opener].to_vec();
    let mut latex = String::new();
    for span in &inlines[opener + 2..] {
        match &span.kind {
            InlineKind::Text { value } => latex.push_str(value),
            _ => latex.push_str(&latex_text(span)),
        }
    }
    Some((prefix, latex.trim().to_string()))
}

#[cfg(feature = "math")]
fn is_raw_dollar_span(span: &InlineSpan, raw_dollar: bool) -> bool {
    raw_dollar
        && span.link.is_none()
        && matches!(&span.kind, InlineKind::Text { value } if value == "$")
}

#[cfg(feature = "math")]
fn latex_text(span: &InlineSpan) -> String {
    match &span.kind {
        InlineKind::Text { value } | InlineKind::Code { value } => value.clone(),
        InlineKind::Math { latex } => format!("${latex}$"),
        InlineKind::Image { alt, .. } => alt.clone(),
        InlineKind::FootnoteRef { label } => format!("[^{label}]"),
        InlineKind::SoftBreak | InlineKind::HardBreak => "\n".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        details_start, fence_closes, fence_opens, inline_code_spans, paragraph_end, preprocess,
        scan_inline_code, span_contains,
    };
    #[cfg(feature = "math")]
    use crate::ir::{InlineKind, InlineSpan, InlineStyle};
    use crate::options::ParseOptions;
    use crate::parser::details;

    fn options() -> ParseOptions {
        ParseOptions::default()
    }

    fn preprocess_text(source: &str) -> String {
        preprocess(source, &options(), 0).text
    }

    fn unclosed_fence(source: &str) -> bool {
        preprocess(source, &options(), 0).unclosed_fence
    }

    #[cfg(feature = "math")]
    #[test]
    fn rewrites_latex_delimiters_outside_code() {
        let text = preprocess_text(r"a \(x+1\) and \[y\] done");
        assert_eq!(text, "a $x+1$ and $$y$$ done");
    }

    #[test]
    fn keeps_latex_delimiters_inside_fenced_code() {
        let source = "```\n\\(x\\)\n\\[y\\]\n```\n";
        assert_eq!(preprocess_text(source), source);
    }

    #[test]
    fn keeps_latex_delimiters_inside_inline_code() {
        let source = "text `\\(x\\)` tail";
        assert_eq!(preprocess_text(source), source);
    }

    #[test]
    fn escaped_backslash_is_not_math() {
        assert_eq!(preprocess_text(r"\\[x\\]"), r"\\[x\\]");
    }

    #[cfg(feature = "math")]
    #[test]
    fn escaped_closers_do_not_end_latex_math() {
        assert_eq!(preprocess_text(r"\(x \\) y\)"), r"$x \\) y$");
        assert_eq!(preprocess_text(r"\(x \\)"), r"\(x \\)");
        assert_eq!(preprocess_text(r"\[x \\] y\]"), r"$$x \\] y$$");
        assert_eq!(preprocess_text(r"\[x \\]"), r"\[x \\]");
        // Odd runs close at the final backslash; even runs leave the `)`/`]`
        // literal so the search continues to the real closer.
        assert_eq!(preprocess_text(r"\(x \\\) y\)"), r"$x \\$ y\)");
        assert_eq!(preprocess_text(r"\(x \\\\) y\)"), r"$x \\\\) y$");
        assert_eq!(preprocess_text(r"\[x \\\] y\]"), r"$$x \\$$ y\]");
        // An odd run leaves the final backslash as a real opener: the first
        // two are a TeX line break (or escaped backslash).
        assert_eq!(preprocess_text(r"\\\(x\)"), r"\\$x$");
    }

    #[test]
    fn blank_line_stops_a_latex_pair() {
        let source = "\\[x\n\nmore text";
        assert_eq!(preprocess_text(source), source);
    }

    #[cfg(feature = "math")]
    #[test]
    fn streaming_trailing_open_bracket_becomes_open_display_math() {
        let options = ParseOptions {
            streaming: true,
            ..ParseOptions::default()
        };
        let text = preprocess("\\[x", &options, 0).text;
        assert_eq!(text, "$$x");
    }

    #[test]
    fn blank_lines_inside_fences_do_not_stall_the_scanner() {
        // Regression: an empty line inside a fenced block is just its newline;
        // the line scanner must make progress and let the parser copy it.
        for source in [
            "```\na\n\nb\n```\n",
            "~~~\n\n~~~\n",
            "````\n\n\n````\n",
            "```\na\n\n",
            "```\n\n",
        ] {
            assert_eq!(preprocess_text(source), source);
        }
    }

    #[test]
    fn tildes_and_backticks_fence_tracking() {
        assert_eq!(fence_opens("```rust"), Some((b'`', 3)));
        assert_eq!(fence_opens("   ~~~"), Some((b'~', 3)));
        assert_eq!(fence_opens("    ```"), None);
        assert_eq!(fence_opens("``"), None);
        assert_eq!(fence_opens("``` a`b"), None);
        assert!(fence_closes("```", (b'`', 3)));
        assert!(fence_closes("````  ", (b'`', 3)));
        assert!(!fence_closes("``", (b'`', 3)));
        assert!(!fence_closes("``` x", (b'`', 3)));
        assert!(!fence_closes("    ```", (b'`', 3)));
    }

    #[test]
    fn detects_trailing_open_fence() {
        assert!(unclosed_fence("```\nx"));
        assert!(!unclosed_fence("```\nx\n```\n"));
        assert!(!unclosed_fence("plain"));
        assert!(unclosed_fence("~~~\n"));
        assert!(unclosed_fence("> ~~~\n> code"));
        assert!(unclosed_fence("- ~~~\n  code"));
        assert!(unclosed_fence("> ```\n> code"));
        assert!(!unclosed_fence("- ~~~\n  code\n  ~~~\n"));
        // Indented code is not a fence, so it has no open fence state.
        assert!(!unclosed_fence("    code\n"));
    }

    #[test]
    fn details_placeholders_replace_blocks() {
        let source = "<details><summary>S</summary>body</details>\nplain\n";
        let result = preprocess(source, &options(), 0);
        assert_eq!(result.details.len(), 1);
        assert_eq!(result.details[0].summary, "S");
        assert_eq!(result.details[0].body, "body");
        let namespace = result
            .placeholder_namespace
            .as_deref()
            .expect("placeholder namespace");
        assert!(!source.contains(namespace));
        assert!(result
            .text
            .contains(&details::placeholder_language(namespace, 0)));
    }

    #[test]
    fn details_are_disabled_by_option() {
        let options = ParseOptions {
            enable_details: false,
            ..ParseOptions::default()
        };
        let source = "<details><summary>S</summary>body</details>\n";
        let result = preprocess(source, &options, 0);
        assert!(result.details.is_empty());
        assert_eq!(result.text, source);
    }

    #[test]
    fn inline_code_spans_require_a_matching_backtick_run() {
        assert!(inline_code_spans("plain text").is_empty());
        assert_eq!(inline_code_spans("a `b` c"), vec![2..5]);
        assert_eq!(inline_code_spans("``a`b`` c"), vec![0..7]);
        // A longer run never closes a shorter opener; the final single run does.
        assert_eq!(inline_code_spans("`a``b`"), vec![0..6]);
        // An unmatched run is literal text, not a code span.
        assert!(inline_code_spans("a `b").is_empty());
        // A run without a closer is reported so callers can look past the line.
        assert_eq!(scan_inline_code("a `b").1, Some(2));
        assert_eq!(scan_inline_code("a `b`").1, None);
    }

    #[test]
    fn paragraph_end_stops_at_the_next_blank_line() {
        assert_eq!(paragraph_end("one\ntwo\n\nthree\n", 0), 8);
        assert_eq!(paragraph_end("one\ntwo\n", 0), 8);
        assert_eq!(paragraph_end("one\r\ntwo\r\n \r\nthree", 0), 10);
    }

    #[test]
    fn details_start_skips_inline_code_occurrences() {
        // A tag after a closed code span still opens a details block.
        let source = "a `x` <details>";
        assert_eq!(details_start(source, source, 0), Some(6));
        // A tag inside a same-line code span never does.
        let source = "`<details><summary>S</summary>b</details>`";
        assert_eq!(details_start(source, source, 0), None);
        // A span may continue on the next line and still cover the tag.
        let source = "`a <details><summary>S</summary>b</details>\nc`\n";
        let line = &source[..source.find('\n').expect("first line")];
        assert_eq!(details_start(source, line, 0), None);
        // A tag in a later code span is skipped in favour of a real one.
        let source = "`<details>` and <details><summary>S</summary>b</details>";
        assert_eq!(details_start(source, source, 0), Some(16));
    }

    /// `find_open_tag_outside_inline_code` resolves span membership by binary
    /// search over the sorted, non-overlapping inline-code ranges. Require it
    /// to agree with the naive scan at every byte boundary over deterministic
    /// backtick/space/prose soups.
    #[test]
    fn span_contains_matches_linear_scan() {
        let mut state = 0x243f_6a88_85a3_08d3u64;
        for _ in 0..500 {
            let mut text = String::new();
            for _ in 0..24 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                text.push(match state % 4 {
                    0 => '`',
                    1 => 'a',
                    2 => ' ',
                    _ => '`',
                });
            }
            let (spans, _) = scan_inline_code(&text);
            for position in 0..=text.len() {
                assert_eq!(
                    span_contains(&spans, position),
                    spans.iter().any(|span| span.contains(&position)),
                    "position {position} in {text:?} with spans {spans:?}"
                );
            }
        }
        assert!(!span_contains(&[], 0));
        let spans = vec![0..2, 3..7, 8..9, 12..20];
        for position in 0..=22 {
            assert_eq!(
                span_contains(&spans, position),
                spans.iter().any(|span| span.contains(&position)),
                "boundary position {position}"
            );
        }
    }

    #[cfg(feature = "math")]
    fn text_span(value: &str) -> InlineSpan {
        InlineSpan {
            kind: InlineKind::Text {
                value: value.to_string(),
            },
            style: InlineStyle::default(),
            link: None,
        }
    }

    #[cfg(feature = "math")]
    fn spans(values: &[&str]) -> Vec<InlineSpan> {
        values.iter().map(|value| text_span(value)).collect()
    }

    #[cfg(feature = "math")]
    #[test]
    fn splits_unclosed_display_math_across_text_events() {
        // pulldown emits the two dollars as separate text events.
        let (prefix, latex) =
            super::split_trailing_unclosed_math(&spans(&["$", "$", "x+1"]), &[true, true, false])
                .expect("open math");
        assert!(prefix.is_empty());
        assert_eq!(latex, "x+1");
    }

    #[cfg(feature = "math")]
    #[test]
    fn splits_unclosed_math_after_prefix_text() {
        let (prefix, latex) = super::split_trailing_unclosed_math(
            &spans(&["before ", "$", "$", "x"]),
            &[false, true, true, false],
        )
        .expect("open");
        assert_eq!(prefix.len(), 1);
        assert!(matches!(&prefix[0].kind, InlineKind::Text { value } if value == "before "));
        assert_eq!(latex, "x");
    }

    #[cfg(feature = "math")]
    #[test]
    fn no_unclosed_math_without_double_dollar() {
        assert!(super::split_trailing_unclosed_math(&spans(&["price $5"]), &[false]).is_none());
        assert!(super::split_trailing_unclosed_math(&[], &[]).is_none());
    }

    #[cfg(feature = "math")]
    #[test]
    fn escaped_or_linked_dollars_do_not_open_math() {
        let escaped = spans(&["$", "$x"]);
        assert!(super::split_trailing_unclosed_math(&escaped, &[false, false]).is_none());

        let mut linked = spans(&["$", "$", "y"]);
        for span in &mut linked {
            span.link = Some(crate::ir::InlineLink {
                url: "https://example.com".to_string(),
                allowed: true,
            });
        }
        assert!(super::split_trailing_unclosed_math(&linked, &[true, true, false]).is_none());
    }

    #[cfg(feature = "math")]
    #[test]
    fn raw_double_dollar_after_an_escaped_pair_still_opens_math() {
        let spans = spans(&["$", "$ then ", "$", "$", "x"]);
        let (prefix, latex) =
            super::split_trailing_unclosed_math(&spans, &[false, false, true, true, false])
                .expect("raw pair");
        assert_eq!(prefix.len(), 2);
        assert_eq!(latex, "x");
    }

    #[cfg(feature = "math")]
    #[test]
    fn latex_reconstruction_covers_every_inline_kind() {
        let spans = vec![
            text_span("$"),
            text_span("$"),
            text_span("a"),
            InlineSpan {
                kind: InlineKind::Code {
                    value: "c".to_string(),
                },
                style: InlineStyle::default(),
                link: None,
            },
            InlineSpan {
                kind: InlineKind::Math {
                    latex: "m".to_string(),
                },
                style: InlineStyle::default(),
                link: Some(crate::ir::InlineLink {
                    url: "u".to_string(),
                    allowed: true,
                }),
            },
            InlineSpan {
                kind: InlineKind::Image {
                    alt: "alt".to_string(),
                    url: "u".to_string(),
                },
                style: InlineStyle::default(),
                link: None,
            },
            InlineSpan {
                kind: InlineKind::FootnoteRef {
                    label: "n".to_string(),
                },
                style: InlineStyle::default(),
                link: None,
            },
            InlineSpan {
                kind: InlineKind::SoftBreak,
                style: InlineStyle::default(),
                link: None,
            },
        ];
        let raw = [true, true, false, false, false, false, false, false];
        let (_, latex) = super::split_trailing_unclosed_math(&spans, &raw).expect("open math");
        assert_eq!(latex, "ac$m$alt[^n]");
    }

    #[cfg(feature = "math")]
    #[test]
    fn latex_pairs_never_end_inside_inline_code() {
        for source in [
            "a \\( b `\\)` c",
            "a \\[ b `\\]` c",
            "a \\( b `\\)` and `\\(` c",
        ] {
            assert_eq!(
                preprocess_text(source),
                source,
                "inline code must not supply a LaTeX closer: {source:?}"
            );
        }
    }

    #[cfg(feature = "math")]
    #[test]
    fn latex_pairs_never_cross_a_fence_or_raw_html_block() {
        for source in [
            "a \\( b\n```\n\\)\n```\n",
            "a \\[ b\n```\n\\]\n```\n",
            "a \\( b\n<div>\n\\)\n</div>\n",
            "a \\[ b\n<div>\n\\]\n</div>\n",
            "> a \\( b\n> ```\n> \\)\n> ```\n",
            "> a \\[ b\n> ```\n> \\]\n> ```\n",
        ] {
            assert_eq!(
                preprocess_text(source),
                source,
                "a closer inside a code/HTML block must not rewrite the opener: {source:?}"
            );
        }
    }

    #[cfg(feature = "math")]
    #[test]
    fn repeated_unmatched_latex_openers_scan_linearly() {
        let single_line = "\\(".repeat(20_000);
        let one_paragraph = ("\\(".repeat(100) + "\n").repeat(100);
        for source in [single_line, one_paragraph] {
            super::reset_scan_work();
            let text = preprocess_text(&source);
            let work = super::take_scan_work();
            assert_eq!(text, source);
            assert!(
                work <= source.len() * 8,
                "closer search scanned {work} bytes for {} bytes of input",
                source.len()
            );
        }
    }

    #[test]
    fn empty_latex_delimiters_remain_literal_text() {
        // The inline branch already refuses an empty body; display delimiters
        // must degrade to literal text too instead of emitting an empty `$$$$`
        // math block. Whitespace-only content follows the same rule.
        for source in [r"\[\]", r"\[  \]", "\\[\n \t \\]", r"\(\)", r"\(  \)"] {
            assert_eq!(
                preprocess_text(source),
                source,
                "empty LaTeX delimiter {source:?} must stay literal"
            );
        }
    }

    /// Unclosed `<details>` candidates must not make the pre-pass scan the
    /// remaining source once per candidate (or once per nested open tag).
    ///
    /// The candidate scan is the most expensive branch of the pre-pass: every
    /// line-start `<details>` that is not closed tries to find its matching
    /// close. A hostile or simply unusual document (many `<details>` openers,
    /// no closers) must stay linear in the input size, because the kernel runs
    /// synchronously on the host's render path and promises to never fail.
    #[test]
    fn repeated_unclosed_details_candidates_scan_linearly() {
        let unclosed = [
            "<details>".repeat(2_000),
            "<details>\n".repeat(2_000),
            "<details>\n\n".repeat(500),
        ];
        for source in unclosed {
            super::reset_scan_work();
            let text = preprocess_text(&source);
            let work = super::take_scan_work();
            assert_eq!(text, source, "the pre-pass must copy unclosed details");
            assert!(
                work <= source.len() * 8,
                "details candidate scan walked {work} bytes for {} bytes of input",
                source.len()
            );
        }
        // A stray closer keeps every other candidate unclosed. Each unclosed
        // candidate is bounded by the source after the fix; this case is
        // reported as a residual (a document with closers but no matching
        // opener still retries the tail scan per candidate), so only the
        // absence of a panic/corruption is asserted here.
        let mut source = "<details>\n\n".repeat(500);
        source.push_str("</details>\n");
        let text = preprocess_text(&source);
        assert!(
            text.contains("__smkd_details_"),
            "the candidate immediately before the stray closer is hoisted"
        );
        assert!(text.len() <= source.len() + 64);
    }

    /// Complete `<details>` blocks must not make the pre-pass rescan the rest
    /// of the source once per block.
    ///
    /// The parser is documented as linear because the host re-parses the whole
    /// accumulated Markdown on each visible streaming update. Rebuilding the
    /// protected ranges and close search from each block's own body made a
    /// document with many complete blocks quadratic: measured debug pre-fix
    /// work was 13,245,951 bytes for 32,800 bytes of input (404x), and 3,200
    /// blocks / 131 KB took 7.4 s. A document of indented `</details>` lines
    /// (each candidate unclosed under the body-relative scan) was worse:
    /// 3,200 blocks / 83 KB took 23.4 s.
    #[test]
    fn repeated_complete_details_blocks_scan_linearly() {
        let complete = "<details><summary>s</summary>x</details>\n".repeat(800);
        let indented_close = "<details>\n    </details>\n\n".repeat(800);
        for source in [complete, indented_close] {
            super::reset_scan_work();
            let text = preprocess_text(&source);
            let work = super::take_scan_work();
            assert!(
                text.contains("__smkd_details_"),
                "complete details blocks must hoist"
            );
            assert!(
                work <= source.len() * 8,
                "details extraction walked {work} bytes for {} bytes of input",
                source.len()
            );
        }
    }

    /// The O(1) suffix-range check used for each container marker must accept
    /// exactly the same suffixes as the full-line predicates it replaced.
    #[test]
    fn line_suffix_ranges_match_full_scans() {
        use super::{is_setext_underline, is_thematic_break, LineSuffixes};

        fn check(line: &str) {
            let suffixes = LineSuffixes::new(line);
            for start in 0..=line.len() {
                let after = &line[start..];
                assert_eq!(
                    suffixes.thematic_break_at(start),
                    is_thematic_break(after),
                    "thematic break predicate at {start} in {line:?}"
                );
                assert_eq!(
                    suffixes.setext_underline_at(start),
                    is_setext_underline(after),
                    "setext underline predicate at {start} in {line:?}"
                );
            }
        }

        for line in [
            "", " ", "\t", "\r", "---", " - - -", "-*---", "---=", "= = =", "\t- - -", "> > >",
            "- - - - ", "= = x", "----", "_ _ _", "***", "---\r", "= = = ", "x- - -", "- - -x",
            "* * * *", "_-_", "===",
        ] {
            check(line);
        }
        // Every string over the marker/whitespace/foreign alphabet up to five
        // bytes; this covers every boundary the range computation relies on.
        let alphabet = b"-*_= \t\rx+>.";
        let mut current: Vec<Vec<u8>> = vec![Vec::new()];
        for _ in 0..5 {
            let mut next = Vec::new();
            for prefix in &current {
                for &byte in alphabet {
                    let mut line = prefix.clone();
                    line.push(byte);
                    check(std::str::from_utf8(&line).expect("ASCII alphabet"));
                    next.push(line);
                }
            }
            current = next;
        }
    }
}
