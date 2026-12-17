//! Built-in diff highlighter.
//!
//! Pure Rust and dependency free: unified diff bodies are tinted line by line
//! so the host renderer can paint added/removed/hunk lines without a grammar.
//! Offsets are UTF-8 byte offsets, exactly like every other [`HighlightSpan`].

use super::CustomHighlighter;
use crate::ir::{HighlightKind, HighlightSpan};

/// Line-level highlighter for unified diffs, registered as `diff` by the host.
#[derive(Debug, Clone, Copy, Default)]
pub struct DiffHighlighter;

impl CustomHighlighter for DiffHighlighter {
    fn highlight(&self, code: &str) -> Vec<HighlightSpan> {
        let mut spans = Vec::new();
        let mut line_start = 0usize;
        while line_start <= code.len() {
            let (line, next_start) = match code[line_start..].find('\n') {
                Some(offset) => (
                    &code[line_start..line_start + offset],
                    line_start + offset + 1,
                ),
                None => (&code[line_start..], code.len() + 1),
            };
            let kind = if line.starts_with("@@") {
                Some(HighlightKind::DiffHunk)
            } else if line.starts_with('+') {
                Some(HighlightKind::DiffAdd)
            } else if line.starts_with('-') {
                Some(HighlightKind::DiffDelete)
            } else {
                None
            };
            if let Some(kind) = kind {
                let end = line_start + line.len();
                if end > line_start {
                    spans.push(HighlightSpan {
                        start: u32::try_from(line_start).unwrap_or(u32::MAX),
                        end: u32::try_from(end).unwrap_or(u32::MAX),
                        kind,
                    });
                }
            }
            if next_start > code.len() {
                break;
            }
            line_start = next_start;
        }
        spans
    }
}

#[cfg(test)]
mod tests {
    use super::DiffHighlighter;
    use crate::highlight::CustomHighlighter;
    use crate::ir::HighlightKind;

    #[test]
    fn empty_input_yields_no_spans() {
        assert!(DiffHighlighter.highlight("").is_empty());
    }

    #[test]
    fn classifies_hunk_add_and_delete_lines() {
        let diff = "@@ -1,3 +1,3 @@\n context\n-old\n+new\n";
        let spans = DiffHighlighter.highlight(diff);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].kind, HighlightKind::DiffHunk);
        assert_eq!(
            &diff[spans[0].start as usize..spans[0].end as usize],
            "@@ -1,3 +1,3 @@"
        );
        assert_eq!(spans[1].kind, HighlightKind::DiffDelete);
        assert_eq!(
            &diff[spans[1].start as usize..spans[1].end as usize],
            "-old"
        );
        assert_eq!(spans[2].kind, HighlightKind::DiffAdd);
        assert_eq!(
            &diff[spans[2].start as usize..spans[2].end as usize],
            "+new"
        );
    }

    #[test]
    fn handles_trailing_line_without_newline_and_multibyte() {
        let diff = "+café 🚀\n-no newline";
        let spans = DiffHighlighter.highlight(diff);
        assert_eq!(spans.len(), 2);
        assert_eq!(
            &diff[spans[0].start as usize..spans[0].end as usize],
            "+café 🚀"
        );
        assert_eq!(
            &diff[spans[1].start as usize..spans[1].end as usize],
            "-no newline"
        );
        assert_eq!(spans[0].end, "+café 🚀".len() as u32);
    }

    #[test]
    fn file_header_markers_follow_the_simple_rule() {
        let diff = "--- a/file\n+++ b/file\n";
        let spans = DiffHighlighter.highlight(diff);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].kind, HighlightKind::DiffDelete);
        assert_eq!(spans[1].kind, HighlightKind::DiffAdd);
    }

    #[test]
    fn empty_added_line_still_covers_its_marker() {
        let spans = DiffHighlighter.highlight("+\n");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].start, 0);
        assert_eq!(spans[0].end, 1);
        assert_eq!(spans[0].kind, HighlightKind::DiffAdd);
    }
}
