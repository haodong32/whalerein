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
use std::ops::Range;

/// Hard recursion limit for nested `<details>`; deeper nesting is passed
/// through as text so hostile input cannot exhaust the stack.
pub(crate) const MAX_DETAILS_DEPTH: u8 = 8;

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
struct BlockState {
    containers: Vec<Container>,
    fence: Option<(u8, usize)>,
    fence_containers: usize,
    html_block: Option<HtmlBlockEnd>,
    html_block_containers: usize,
    paragraph_open: bool,
}

impl BlockState {
    fn analyze_line(&mut self, line: &str, skip_html_start: bool) -> LineAction {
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
            return LineAction::Prose;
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
            return LineAction::Code;
        }
        if let Some(html) = self.html_block {
            match html {
                HtmlBlockEnd::Contains(end) => {
                    if details::find_ci(&line[cursor.pos..], end).is_some() {
                        self.html_block = None;
                        self.html_block_containers = 0;
                    }
                    self.paragraph_open = false;
                    return LineAction::Code;
                }
                HtmlBlockEnd::BlankLine => {
                    if blank {
                        self.html_block = None;
                        self.html_block_containers = 0;
                        self.paragraph_open = false;
                        return LineAction::Prose;
                    }
                    self.paragraph_open = false;
                    return LineAction::Code;
                }
            }
        }

        if blank {
            self.paragraph_open = false;
            return LineAction::Prose;
        }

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
            let after = &line[cursor.pos..];
            if is_thematic_break(after) {
                cursor = save;
                break;
            }
            if self.paragraph_open && is_setext_underline(after) {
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
            return LineAction::Prose;
        }
        let mut content_cursor = cursor.clone();
        let indent = content_cursor.scan_space_upto(4);
        if indent == 4 {
            if self.paragraph_open {
                // An indented code block cannot interrupt a paragraph; these
                // lines are lazy paragraph continuations.
                return LineAction::Prose;
            }
            self.paragraph_open = false;
            return LineAction::Code;
        }
        cursor = content_cursor;
        let rest = &line[cursor.pos..];
        if !skip_html_start {
            if let Some(html) = html_block_start(rest, self.paragraph_open) {
                let ends_same_line = match html {
                    HtmlBlockEnd::Contains(end) => details::find_ci(rest, end).is_some(),
                    HtmlBlockEnd::BlankLine => false,
                };
                if !ends_same_line {
                    self.html_block = Some(html);
                    self.html_block_containers = self.containers.len();
                }
                self.paragraph_open = false;
                return LineAction::Code;
            }
        }
        if let Some(open) = fence_opens(rest) {
            self.fence = Some(open);
            self.fence_containers = self.containers.len();
            self.paragraph_open = false;
            return LineAction::Code;
        }
        let content = rest.trim_start_matches(' ').trim_end_matches('\r');
        let setext = self.paragraph_open && is_setext_underline(content);
        self.paragraph_open = !content.is_empty()
            && !is_atx_heading(content)
            && !is_thematic_break(content)
            && !setext;
        LineAction::Prose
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
        let mut action = self.blocks.analyze_line(line, details_offset.is_some());
        if let Some(offset) = details_offset {
            // `details_start` only sees the line's own prefix. A line that
            // continues an open blockquote or list item (including a lazy
            // continuation) is still nested in that container after
            // `analyze_line` retains it, so its `<details>` must stay literal
            // raw HTML in place instead of being hoisted to the root.
            if action != LineAction::Code && self.blocks.containers.is_empty() {
                let start = self.index + offset;
                if let Some((end, fragment)) = details::extract(self.source, start) {
                    let prefix_end =
                        self.index + line[..offset].trim_end_matches([' ', '\t']).len();
                    if prefix_end > self.index {
                        // The prose before a hoisted block is its own
                        // paragraph, so it takes the same inline pre-pass as
                        // any other line: inline code stays verbatim and LaTeX
                        // delimiters become math instead of being copied raw.
                        self.copy_inline_prefix(prefix_end);
                        self.out.push('\n');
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
            action = self.blocks.analyze_line(line, false);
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
        let mut cursor = start + run;
        while cursor < end {
            if self.bytes[cursor] == b'`' {
                let closing = run_length(&self.bytes[cursor..], b'`');
                if closing == run && cursor + closing <= end {
                    cursor += closing;
                    self.out.push_str(&self.source[start..cursor]);
                    self.index = cursor;
                    return;
                }
                cursor += closing;
            } else {
                cursor += 1;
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
        if index > 0 && self.bytes[index - 1] == b'\\' {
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
                    // stays literal text so following paragraphs survive.
                    if allow_unclosed_display
                        && self.options.streaming
                        && !self.has_blank_line_after(end)
                    {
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
    fn find_close(&self, needle: &str, end: usize) -> Option<usize> {
        let from = self.index + 2;
        if from > end {
            return None;
        }
        let rest = &self.source[from..end];
        let offset = rest.find(needle)?;
        if rest[..offset].contains("\n\n") {
            return None;
        }
        Some(from + offset)
    }

    #[cfg(feature = "math")]
    fn has_blank_line_after(&self, end: usize) -> bool {
        let from = (self.index + 2).min(end);
        self.source[from..end].contains("\n\n")
    }
}

fn run_length(bytes: &[u8], byte: u8) -> usize {
    bytes
        .iter()
        .take_while(|&&candidate| candidate == byte)
        .count()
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
        let inside = if line_spans.iter().any(|span| span.contains(&position)) {
            true
        } else if cross_line_open.is_some_and(|start| start < position) {
            // The tag follows an opener that no run on this line closes, so the
            // span may continue on the next lines. Inline code never crosses a
            // blank line, so the paragraph window resolves it.
            window_spans
                .get_or_insert_with(|| {
                    let window = &source[line_start..paragraph_end(source, line_start)];
                    inline_code_spans(window)
                })
                .iter()
                .any(|span| span.contains(&position))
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
fn inline_code_spans(text: &str) -> Vec<Range<usize>> {
    scan_inline_code(text).0
}

/// Inline code spans in `text`, plus the offset of the first backtick run that
/// no later run in `text` closes (its span may continue on a following line).
///
/// A backtick run opens a code span only when a later run of exactly the same
/// length closes it (CommonMark); an unmatched run is literal text.
fn scan_inline_code(text: &str) -> (Vec<Range<usize>>, Option<usize>) {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut unmatched = None;
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'`' {
            index += 1;
            continue;
        }
        let start = index;
        let run = run_length(&bytes[start..], b'`');
        let mut cursor = start + run;
        let mut close = None;
        while cursor < bytes.len() {
            if bytes[cursor] == b'`' {
                let closing = run_length(&bytes[cursor..], b'`');
                if closing == run {
                    close = Some(cursor + closing);
                    break;
                }
                cursor += closing;
            } else {
                cursor += 1;
            }
        }
        match close {
            Some(end) => {
                spans.push(start..end);
                index = end;
            }
            None => {
                unmatched.get_or_insert(start);
                index = start + run;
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
    for (tag, close) in [
        ("pre", "</pre>"),
        ("style", "</style>"),
        ("script", "</script>"),
        ("textarea", "</textarea>"),
    ] {
        let Some(prefix) = after_lt.get(..tag.len()) else {
            continue;
        };
        if prefix.eq_ignore_ascii_case(tag) {
            let tail = &after_lt[tag.len()..];
            if tail.is_empty()
                || tail.starts_with('>')
                || tail
                    .bytes()
                    .next()
                    .is_some_and(|byte| byte.is_ascii_whitespace())
            {
                return Some(HtmlBlockEnd::Contains(close));
            }
        }
    }
    if after_lt.starts_with("!--") {
        return Some(HtmlBlockEnd::Contains("-->"));
    }
    if after_lt.starts_with('?') {
        return Some(HtmlBlockEnd::Contains("?>"));
    }
    if after_lt.starts_with("![CDATA[") {
        return Some(HtmlBlockEnd::Contains("]]>"));
    }
    if let Some(rest) = after_lt.strip_prefix('!') {
        if rest
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic())
        {
            return Some(HtmlBlockEnd::Contains(">"));
        }
    }
    None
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
        scan_inline_code,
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
}
