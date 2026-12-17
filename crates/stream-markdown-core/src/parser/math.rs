//! `\(...\)` / `\[...\]` preprocessing and the source scanner that keeps every
//! extension out of fenced and inline code.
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

/// Hard recursion limit for nested `<details>`; deeper nesting is passed
/// through as text so hostile input cannot exhaust the stack.
pub(crate) const MAX_DETAILS_DEPTH: u8 = 8;

/// Result of the source pre-pass.
pub(crate) struct Preprocessed {
    /// Rewritten source handed to `pulldown-cmark`.
    pub(crate) text: String,
    /// Extracted `<details>` fragments in placeholder order.
    pub(crate) details: Vec<DetailFragment>,
}

/// Rewrite source-level extensions outside fenced and inline code.
pub(crate) fn preprocess(source: &str, options: &ParseOptions, details_depth: u8) -> Preprocessed {
    Scanner {
        source,
        bytes: source.as_bytes(),
        options,
        details_depth,
        out: String::with_capacity(source.len() + 16),
        details: Vec::new(),
        fence: None,
        index: 0,
        line_start: 0,
    }
    .run()
}

/// True when the document ends inside an unclosed fenced code block.
///
/// The parser uses this to mark the trailing code block `is_closed = false`
/// while streaming.
pub(crate) fn ends_in_open_fence(source: &str) -> bool {
    let mut fence: Option<(u8, usize)> = None;
    for line in source.split('\n') {
        match fence {
            Some(open) => {
                if fence_closes(line, open) {
                    fence = None;
                }
            }
            None => {
                if let Some(open) = fence_opens(line) {
                    fence = Some(open);
                }
            }
        }
    }
    fence.is_some()
}

struct Scanner<'a> {
    source: &'a str,
    bytes: &'a [u8],
    options: &'a ParseOptions,
    details_depth: u8,
    out: String,
    details: Vec<DetailFragment>,
    fence: Option<(u8, usize)>,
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
                self.copy_inline_code();
                continue;
            }
            #[cfg(feature = "math")]
            if self.options.enable_math && byte == b'\\' && self.rewrite_latex_delimiter() {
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
        Preprocessed {
            text: self.out,
            details: self.details,
        }
    }

    /// Handle fenced code and `<details>` blocks that start a line; returns
    /// true when the whole line (or block) was consumed.
    fn scan_line_start(&mut self) -> bool {
        let end_of_line = self.line_end();
        // An empty line sits directly on its newline: there is no line text to
        // consume. Returning `true` here would make no progress (index stays on
        // the newline and `line_start` never moves), so let `run` copy the
        // newline instead. This is the only no-progress case in this function;
        // the fence and details branches below always advance `index`.
        if end_of_line == self.index {
            return false;
        }
        let line = &self.source[self.index..end_of_line];
        if let Some(open) = self.fence {
            if fence_closes(line, open) {
                self.fence = None;
            }
            self.out.push_str(line);
            self.index = end_of_line;
            return true;
        }
        if let Some(open) = fence_opens(line) {
            self.fence = Some(open);
            self.out.push_str(line);
            self.index = end_of_line;
            return true;
        }
        if self.options.enable_details && self.details_depth < MAX_DETAILS_DEPTH {
            if let Some(offset) = details_start(line) {
                let start = self.index + offset;
                if let Some((end, fragment)) = details::extract(self.source, start) {
                    self.details.push(fragment);
                    let placeholder =
                        details::placeholder_fence(self.details.len().saturating_sub(1));
                    self.out.push_str(&placeholder);
                    self.index = end;
                    self.line_start = usize::MAX;
                    return true;
                }
            }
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

    fn copy_inline_code(&mut self) {
        let start = self.index;
        let run = run_length(&self.bytes[start..], b'`');
        let mut cursor = start + run;
        while cursor < self.bytes.len() {
            if self.bytes[cursor] == b'`' {
                let closing = run_length(&self.bytes[cursor..], b'`');
                if closing == run {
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

    #[cfg(feature = "math")]
    fn rewrite_latex_delimiter(&mut self) -> bool {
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
                let Some(close) = self.find_close("\\)") else {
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
            b'[' => match self.find_close("\\]") {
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
                    if self.options.streaming && !self.has_blank_line_after() {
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
    fn find_close(&self, needle: &str) -> Option<usize> {
        let from = self.index + 2;
        let rest = &self.source[from..];
        let offset = rest.find(needle)?;
        if rest[..offset].contains("\n\n") {
            return None;
        }
        Some(from + offset)
    }

    #[cfg(feature = "math")]
    fn has_blank_line_after(&self) -> bool {
        self.source[self.index + 2..].contains("\n\n")
    }
}

fn run_length(bytes: &[u8], byte: u8) -> usize {
    bytes
        .iter()
        .take_while(|&&candidate| candidate == byte)
        .count()
}

/// Offset of a block-level `<details` opening tag in `line`, if any.
fn details_start(line: &str) -> Option<usize> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let offset = details::find_open_tag(line)?;
    Some(indent + offset)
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

/// Split a trailing unterminated `$$` out of the document's last paragraph.
///
/// Returns the prefix spans (still a paragraph) and the open formula source.
#[cfg(feature = "math")]
pub(crate) fn split_trailing_unclosed_math(
    inlines: &[InlineSpan],
) -> Option<(Vec<InlineSpan>, String)> {
    let mut projection = String::new();
    let mut segment_start: Vec<Option<usize>> = Vec::with_capacity(inlines.len());
    for span in inlines {
        match &span.kind {
            InlineKind::Text { value } => {
                segment_start.push(Some(projection.len()));
                projection.push_str(value);
            }
            InlineKind::SoftBreak | InlineKind::HardBreak => {
                segment_start.push(None);
                projection.push('\n');
            }
            _ => {
                segment_start.push(None);
                // A sentinel that can never be part of a `$$` pair.
                projection.push('\u{0}');
            }
        }
    }
    let opener = projection.find("$$")?;
    let first_segment = inlines
        .iter()
        .enumerate()
        .rev()
        .find(|(index, _)| segment_start[*index].is_some_and(|start| start <= opener))?
        .0;
    let segment = segment_start[first_segment]?;
    let value = match &inlines[first_segment].kind {
        InlineKind::Text { value } => value,
        _ => return None,
    };
    let prefix_end = opener - segment;
    let mut prefix: Vec<InlineSpan> = inlines[..first_segment].to_vec();
    if prefix_end > 0 {
        let mut span = inlines[first_segment].clone();
        span.kind = InlineKind::Text {
            value: value[..prefix_end].to_string(),
        };
        prefix.push(span);
    }
    let after = opener + 2;
    let mut latex = String::new();
    for (index, span) in inlines.iter().enumerate().skip(first_segment) {
        if let InlineKind::Text { value } = &span.kind {
            let start = segment_start[index]?;
            let end = start + value.len();
            if after >= end {
                continue;
            }
            if after > start {
                latex.push_str(&value[after - start..]);
            } else {
                latex.push_str(value);
            }
        } else {
            latex.push_str(&latex_text(span));
        }
    }
    Some((prefix, latex.trim().to_string()))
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
    use super::{ends_in_open_fence, fence_closes, fence_opens, preprocess};
    #[cfg(feature = "math")]
    use crate::ir::{InlineKind, InlineSpan, InlineStyle};
    use crate::options::ParseOptions;

    fn options() -> ParseOptions {
        ParseOptions::default()
    }

    fn preprocess_text(source: &str) -> String {
        preprocess(source, &options(), 0).text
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
        assert!(ends_in_open_fence("```\nx"));
        assert!(!ends_in_open_fence("```\nx\n```\n"));
        assert!(!ends_in_open_fence("plain"));
        assert!(ends_in_open_fence("~~~\n"));
    }

    #[test]
    fn details_placeholders_replace_blocks() {
        let source = "<details><summary>S</summary>body</details>\nplain\n";
        let result = preprocess(source, &options(), 0);
        assert_eq!(result.details.len(), 1);
        assert_eq!(result.details[0].summary, "S");
        assert_eq!(result.details[0].body, "body");
        assert!(result.text.contains("__smkd_details_0__"));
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
            super::split_trailing_unclosed_math(&spans(&["$", "$", "x+1"])).expect("open math");
        assert!(prefix.is_empty());
        assert_eq!(latex, "x+1");
    }

    #[cfg(feature = "math")]
    #[test]
    fn splits_unclosed_math_after_prefix_text() {
        let (prefix, latex) =
            super::split_trailing_unclosed_math(&spans(&["before ", "$", "$", "x"])).expect("open");
        assert_eq!(prefix.len(), 1);
        assert!(matches!(&prefix[0].kind, InlineKind::Text { value } if value == "before "));
        assert_eq!(latex, "x");
    }

    #[cfg(feature = "math")]
    #[test]
    fn no_unclosed_math_without_double_dollar() {
        assert!(super::split_trailing_unclosed_math(&spans(&["price $5"])).is_none());
        assert!(super::split_trailing_unclosed_math(&[]).is_none());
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
        let (_, latex) = super::split_trailing_unclosed_math(&spans).expect("open math");
        assert_eq!(latex, "ac$m$alt[^n]");
    }
}
