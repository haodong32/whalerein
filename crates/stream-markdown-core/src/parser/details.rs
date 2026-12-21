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
    let opening_end = start + rest.find('>')? + 1;
    let body = &source[opening_end..];
    let protected = protected_ranges(body);
    let mut depth = 1usize;
    let mut cursor = 0usize;
    let (close_start, close_end) = loop {
        let next_open = next_structural_tag(body, cursor, "<details", &protected);
        let next_close = next_structural_tag(body, cursor, "</details", &protected);
        match (next_open, next_close) {
            (Some((open, open_end)), Some((close, _))) if open < close => {
                depth += 1;
                cursor = open_end;
            }
            (_, Some((close, close_gt))) => {
                depth -= 1;
                if depth == 0 {
                    break (opening_end + close, opening_end + close_gt);
                }
                cursor = close_gt;
            }
            (Some((_, open_end)), None) => {
                depth += 1;
                cursor = open_end;
            }
            (None, None) => return None,
        }
    };
    let inner = &source[opening_end..close_start];
    let (summary, body_source) = match find_ci(inner, "<summary") {
        Some(summary_open) => {
            let tag_end = summary_open + inner[summary_open..].find('>')? + 1;
            let summary_close = find_ci(&inner[tag_end..], "</summary>")
                .map(|offset| tag_end + offset)
                .unwrap_or(tag_end);
            let summary = inner[tag_end..summary_close].trim().to_string();
            let body_start = (summary_close + "</summary>".len()).min(inner.len());
            (summary, inner[body_start..].trim().to_string())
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

/// Byte ranges that cannot contain structural `<details>` tags: fenced,
/// indented and raw-HTML-adjacent code lines reported by the shared block
/// scanner, plus inline code spans in the remaining prose segments.
fn protected_ranges(body: &str) -> Vec<Range<usize>> {
    let mut blocks = BlockState::new();
    let mut code_ranges: Vec<Range<usize>> = Vec::new();
    let mut code_start: Option<usize> = None;
    let mut cursor = 0usize;
    while cursor < body.len() {
        let end = body[cursor..]
            .find('\n')
            .map_or(body.len(), |offset| cursor + offset);
        let line = &body[cursor..end];
        if blocks.line_is_details_protected(line) {
            if code_start.is_none() {
                code_start = Some(cursor);
            }
        } else if let Some(start) = code_start.take() {
            code_ranges.push(start..cursor);
        }
        cursor = if end < body.len() {
            end + 1
        } else {
            body.len()
        };
    }
    if let Some(start) = code_start {
        code_ranges.push(start..body.len());
    }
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

/// Next `<details` or `</details` tag at or after `from` that is not inside a
/// protected code range. Returns the tag start and the offset past its `>`.
fn next_structural_tag(
    body: &str,
    from: usize,
    needle: &str,
    protected: &[Range<usize>],
) -> Option<(usize, usize)> {
    let mut search = from;
    let mut protected_index = protected.partition_point(|range| range.end <= from);
    loop {
        let offset = find_ci(&body[search..], needle)?;
        let position = search + offset;
        let after = body.as_bytes().get(position + needle.len()).copied();
        let boundary =
            after.is_none_or(|byte| byte == b'>' || byte == b'/' || byte.is_ascii_whitespace());
        if !boundary {
            search = position + 1;
            continue;
        }
        let Some(gt) = body[position + needle.len()..].find('>') else {
            search = position + needle.len();
            continue;
        };
        let tag_end = position + needle.len() + gt + 1;
        while protected_index < protected.len() && protected[protected_index].end <= position {
            protected_index += 1;
        }
        if let Some(range) = protected.get(protected_index) {
            if range.start <= position {
                search = range.end.max(position + 1);
                continue;
            }
        }
        return Some((position, tag_end));
    }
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
    fn extraction_reports_plain_fragments() {
        let fragment = DetailFragment {
            summary: "s".to_string(),
            body: "b".to_string(),
        };
        assert_eq!(fragment.body, "b");
    }
}
