//! Rubricator-backed highlighting: Pygments' lexers compiled to Rust.
//!
//! One [`Lexer`] per canonical language turns code into Pygments tokens; this
//! module maps those tokens onto the kernel's semantic [`HighlightKind`]s and
//! translates rubricator's normalised byte offsets back to the caller's input.

use ::rubricator::{Lexer, Options};

use super::registry::CustomHighlighter;
use crate::ir::{HighlightKind, HighlightSpan};

/// [`CustomHighlighter`] backed by exactly one rubricator lexer.
pub(crate) struct RubricatorHighlighter {
    lexer: Lexer,
}

impl RubricatorHighlighter {
    /// Build a highlighter for a rubricator (Pygments) lexer alias or name.
    ///
    /// Returns `None` when this build does not include that lexer.
    pub(crate) fn new(name: &str) -> Option<Self> {
        Lexer::by_name(name).map(|lexer| Self { lexer })
    }
}

impl CustomHighlighter for RubricatorHighlighter {
    fn highlight(&self, code: &str) -> Vec<HighlightSpan> {
        highlight(self.lexer, code)
    }
}

/// Pygments token names mapped onto semantic kinds.
///
/// The table is ordered specific-first: [`token_kind`] returns the first entry
/// that equals the token name or is its dot-separated prefix, so entries such
/// as `Name.Builtin.Pseudo` must precede `Name.Builtin` and `Name.Function`
/// must precede any bare `Name` entry (which stays unclassified on purpose).
const TOKEN_KINDS: &[(&str, HighlightKind)] = &[
    ("Keyword.Type", HighlightKind::Type),
    ("Keyword.Constant", HighlightKind::Constant),
    ("Keyword", HighlightKind::Keyword),
    ("Name.Function", HighlightKind::Function),
    ("Name.Class", HighlightKind::Type),
    ("Name.Exception", HighlightKind::Type),
    ("Name.Namespace", HighlightKind::Type),
    ("Name.Builtin.Pseudo", HighlightKind::Variable),
    ("Name.Builtin", HighlightKind::Type),
    ("Name.Decorator", HighlightKind::Attribute),
    ("Name.Attribute", HighlightKind::Property),
    ("Name.Variable", HighlightKind::Variable),
    ("Name.Constant", HighlightKind::Constant),
    ("Name.Label", HighlightKind::Variable),
    ("Name.Tag", HighlightKind::Tag),
    ("Name.Entity", HighlightKind::Constant),
    ("Literal.String.Escape", HighlightKind::Escape),
    ("Literal.String.Interpol", HighlightKind::Escape),
    ("Literal.String", HighlightKind::String),
    ("Literal.Number", HighlightKind::Number),
    ("Literal", HighlightKind::Constant),
    ("Comment.Preproc", HighlightKind::Attribute),
    ("Comment", HighlightKind::Comment),
    ("Operator.Word", HighlightKind::Keyword),
    ("Operator", HighlightKind::Operator),
    ("Punctuation", HighlightKind::Punctuation),
];

/// Append a span, merging it into the previous one when both are adjacent and
/// share a kind (Pygments emits consecutive tokens of one class routinely).
fn push_merged(spans: &mut Vec<HighlightSpan>, span: HighlightSpan) {
    if let Some(last) = spans.last_mut() {
        if last.kind == span.kind && last.end == span.start {
            last.end = span.end;
            return;
        }
    }
    spans.push(span);
}

/// Map a Pygments token name to a semantic kind.
///
/// Unclassified tokens (`Text`, `Whitespace`, `Error`, a bare `Name`, ...) keep
/// the theme's default foreground, matching Pygments' default style.
fn token_kind(name: &str) -> Option<HighlightKind> {
    TOKEN_KINDS.iter().find_map(|(prefix, kind)| {
        if name == *prefix {
            Some(*kind)
        } else {
            name.strip_prefix(prefix)
                .filter(|rest| rest.starts_with('.'))
                .map(|_| *kind)
        }
    })
}

/// Highlight `code`, returning spans in the caller's original byte coordinate
/// space.
fn highlight(lexer: Lexer, code: &str) -> Vec<HighlightSpan> {
    if code.is_empty() {
        return Vec::new();
    }
    // Keep every transformation Pygments applies out of the token text: with
    // `stripnl`/`ensurenl` off, the lexer only drops a leading BOM and folds
    // CRLF/CR into LF, which `normalized_byte_map` reverses.
    let options = Options::new().stripnl(false).ensurenl(false);
    let tokens = lexer.tokens_with(code, &options);
    let map =
        (code.contains('\r') || code.starts_with('\u{feff}')).then(|| normalized_byte_map(code));

    let mut spans: Vec<HighlightSpan> = Vec::new();
    let mut offset = 0usize;
    for (token, text) in tokens.iter() {
        let length = text.len();
        if length == 0 {
            continue;
        }
        let start = offset;
        offset += length;
        let Some(kind) = token_kind(token.name()) else {
            continue;
        };
        let (start, end) = match &map {
            Some(map) => (map[start], map[offset]),
            None => (start as u32, offset as u32),
        };
        debug_assert!(end as usize <= code.len(), "span past end of code");
        debug_assert!(
            code.is_char_boundary(start as usize) && code.is_char_boundary(end as usize),
            "span must fall on UTF-8 boundaries"
        );
        if start < end {
            push_merged(&mut spans, HighlightSpan { start, end, kind });
        }
    }
    spans
}

/// Map every normalised byte index back to the original input.
///
/// The returned vector has one entry per normalised byte plus a final entry for
/// the end offset. Normalisation only removes a leading BOM and folds CRLF/CR
/// into a single LF, so this is a linear walk over the input.
fn normalized_byte_map(code: &str) -> Vec<u32> {
    let bytes = code.as_bytes();
    let mut map = Vec::with_capacity(bytes.len() + 1);
    let mut index = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        3
    } else {
        0
    };
    while index < bytes.len() {
        map.push(index as u32);
        if bytes[index] == b'\r' {
            index += if bytes.get(index + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
        } else {
            index += 1;
        }
    }
    map.push(bytes.len() as u32);
    map
}

#[cfg(test)]
mod tests {
    use super::{normalized_byte_map, token_kind, RubricatorHighlighter};
    use crate::highlight::CustomHighlighter;
    use crate::ir::HighlightKind;

    #[test]
    fn token_kinds_use_specific_prefixes_first() {
        assert_eq!(token_kind("Keyword.Type"), Some(HighlightKind::Type));
        assert_eq!(
            token_kind("Keyword.Constant"),
            Some(HighlightKind::Constant)
        );
        assert_eq!(
            token_kind("Keyword.Declaration"),
            Some(HighlightKind::Keyword)
        );
        assert_eq!(
            token_kind("Name.Function.Magic"),
            Some(HighlightKind::Function)
        );
        assert_eq!(token_kind("Name.Class"), Some(HighlightKind::Type));
        assert_eq!(
            token_kind("Name.Builtin.Pseudo"),
            Some(HighlightKind::Variable)
        );
        assert_eq!(token_kind("Name.Builtin"), Some(HighlightKind::Type));
        assert_eq!(token_kind("Name.Attribute"), Some(HighlightKind::Property));
        assert_eq!(token_kind("Name.Tag"), Some(HighlightKind::Tag));
        assert_eq!(
            token_kind("Literal.String.Escape"),
            Some(HighlightKind::Escape)
        );
        assert_eq!(
            token_kind("Literal.String.Double"),
            Some(HighlightKind::String)
        );
        assert_eq!(
            token_kind("Literal.Number.Integer"),
            Some(HighlightKind::Number)
        );
        assert_eq!(
            token_kind("Comment.Preproc"),
            Some(HighlightKind::Attribute)
        );
        assert_eq!(token_kind("Operator.Word"), Some(HighlightKind::Keyword));
        assert_eq!(token_kind("Punctuation"), Some(HighlightKind::Punctuation));
    }

    #[test]
    fn unclassified_tokens_stay_plain() {
        assert_eq!(token_kind("Text"), None);
        assert_eq!(token_kind("Text.Whitespace"), None);
        assert_eq!(token_kind("Name"), None);
        assert_eq!(token_kind("Error"), None);
        assert_eq!(token_kind("Keywordish"), None);
    }

    #[test]
    fn normalized_byte_map_handles_bom_and_line_endings() {
        let plain = normalized_byte_map("ab\ncd");
        assert_eq!(plain, vec![0, 1, 2, 3, 4, 5]);

        let crlf = normalized_byte_map("a\r\nb\rc");
        // normalised: "a\nb\nc" -> original indices 0,1,3,4,5,6
        assert_eq!(crlf, vec![0, 1, 3, 4, 5, 6]);

        let bom = normalized_byte_map("\u{feff}x");
        // The BOM is dropped, so `x` maps to original byte 3 and the end to 4.
        assert_eq!(bom, vec![3, 4]);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn rust_spans_are_ordered_and_classified() {
        let highlighter = RubricatorHighlighter::new("Rust").expect("rust lexer");
        let code = "// note\nfn main() -> i32 { let x: u32 = 42; \"值\" }";
        let spans = highlighter.highlight(code);
        assert!(!spans.is_empty());
        let mut previous_end = 0;
        for span in &spans {
            assert!(span.start >= previous_end, "spans must not overlap");
            assert!(span.end > span.start);
            assert!(code.is_char_boundary(span.start as usize));
            assert!(code.is_char_boundary(span.end as usize));
            previous_end = span.end;
        }
        let kinds: std::collections::HashSet<HighlightKind> =
            spans.iter().map(|span| span.kind).collect();
        for expected in [
            HighlightKind::Comment,
            HighlightKind::Keyword,
            HighlightKind::Function,
            HighlightKind::Type,
            HighlightKind::Number,
            HighlightKind::String,
        ] {
            assert!(kinds.contains(&expected), "missing {expected:?}");
        }
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn crlf_and_bom_inputs_keep_original_offsets() {
        let highlighter = RubricatorHighlighter::new("Rust").expect("rust lexer");
        let code = "\u{feff}// note\r\nfn main() {}\r\n";
        let spans = highlighter.highlight(code);
        let comment = spans
            .iter()
            .find(|span| span.kind == HighlightKind::Comment)
            .expect("comment span");
        // Pygments' comment tokens include the line end, so the span covers
        // the original CRLF too; the text itself still starts at the `//`.
        let comment_text = &code[comment.start as usize..comment.end as usize];
        assert_eq!(comment_text.trim_end(), "// note");
        assert!(comment_text.ends_with("\r\n"));
        let keyword = spans
            .iter()
            .find(|span| span.kind == HighlightKind::Keyword)
            .expect("keyword span");
        assert_eq!(&code[keyword.start as usize..keyword.end as usize], "fn");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn empty_and_plain_code_yields_no_spans() {
        let highlighter = RubricatorHighlighter::new("Rust").expect("rust lexer");
        assert!(highlighter.highlight("").is_empty());
        assert!(highlighter.highlight("   \n\t\n").is_empty());
    }

    #[test]
    fn adjacent_spans_of_one_kind_merge() {
        let mut spans = Vec::new();
        for (start, end, kind) in [
            (0, 2, HighlightKind::Keyword),
            (2, 4, HighlightKind::Keyword),
            (5, 6, HighlightKind::String),
        ] {
            super::push_merged(&mut spans, crate::ir::HighlightSpan { start, end, kind });
        }
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].end, 4);
    }

    #[test]
    fn missing_lexer_is_reported() {
        // `php` is not one of the kernel's languages, so no build of this
        // crate embeds its lexer.
        assert!(RubricatorHighlighter::new("php").is_none());
    }
}
