//! Deterministic adversarial-input sweep for the StreamMarkdown kernel.
//!
//! The parser promises it never fails and never panics on arbitrary input.
//! These tests drive a fixed pseudo-random generator over Markdown/HTML/math
//! token soup and repeat pathological delimiter runs, so combinations of
//! details, fences, math, inline code, raw HTML and nesting are exercised
//! without a network or a fuzzer. They are a cheap permanent guard against
//! panics, hangs and arena corruption on hostile model output.

mod common;

use common::{assert_arena_integrity, engine};
use stream_markdown_core::{MarkdownBlockKind, MarkdownDocument, ParseOptions};

fn xorshift(state: &mut u64) -> u64 {
    let mut value = *state;
    value ^= value << 13;
    value ^= value >> 7;
    value ^= value << 17;
    *state = value;
    value
}

const TOKENS: &[&str] = &[
    "<details>",
    "</details>",
    "<details open>",
    "<DETAILS>",
    "<summary>",
    "</summary>",
    "<summary>Label</summary>",
    "<p>",
    "</p>",
    "<pre>",
    "</pre>",
    "<script>",
    "</script>",
    "<style>",
    "</style>",
    "<textarea>",
    "</textarea>",
    "<!--",
    "-->",
    "<![CDATA[",
    "]]>",
    "<?",
    "?>",
    "<!X",
    "<br>",
    "<br/>",
    "<br />",
    "</br>",
    "<div>",
    "</div>",
    "```",
    "````",
    "~~~",
    "```rust\n",
    "```\n",
    "    ",
    "\t",
    "\n",
    "\n\n",
    "\r\n",
    "> ",
    ">",
    "- ",
    "* ",
    "1. ",
    "|",
    "|---|",
    "`",
    "``",
    "````",
    "\\(",
    "\\)",
    "\\[",
    "\\]",
    "$$",
    "$",
    "\\",
    "\\\\",
    "[",
    "]",
    "](",
    ")",
    "![",
    "javascript:",
    "https://",
    "mailto:",
    "*",
    "**",
    "_",
    "__",
    "~~",
    "&",
    "&amp;",
    "#",
    "##",
    "---",
    "***",
    "é",
    "日本語",
    "😀",
    "\u{feff}",
    "\u{200b}",
    "\u{ff3c}",
    "a",
    "b",
    " ",
    "x",
];

fn soup(seed: &mut u64, tokens: usize) -> String {
    let mut text = String::new();
    for _ in 0..tokens {
        let index = (xorshift(seed) as usize) % TOKENS.len();
        text.push_str(TOKENS[index]);
    }
    text
}

fn check_document(text: &str, document: &MarkdownDocument) {
    assert_arena_integrity(document);
    let text_len = text.len();
    for block in &document.blocks {
        match &block.kind {
            MarkdownBlockKind::Code { content, .. } => {
                assert!(
                    content.len() <= text_len + 16,
                    "code content longer than the input plus fences"
                );
            }
            MarkdownBlockKind::MathBlock { latex, .. } => {
                assert!(latex.len() <= text_len + 16);
            }
            MarkdownBlockKind::Details { summary, .. } => {
                let _ = summary.len();
            }
            MarkdownBlockKind::Table { headers, rows, .. } => {
                for cell in headers {
                    let _ = cell.len();
                }
                for row in rows {
                    for cell in row {
                        let _ = cell.len();
                    }
                }
            }
            _ => {}
        }
    }
}

#[test]
fn adversarial_token_soup_never_panics_and_stays_integrity_clean() {
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let options_list = [
        ParseOptions::default(),
        ParseOptions {
            streaming: true,
            ..ParseOptions::default()
        },
        ParseOptions {
            max_nesting_depth: 0,
            ..ParseOptions::default()
        },
        ParseOptions {
            max_nesting_depth: 1,
            enable_details: false,
            ..ParseOptions::default()
        },
    ];
    for case in 0..400 {
        let tokens = 1 + (xorshift(&mut seed) as usize % 60);
        let text = soup(&mut seed, tokens);
        for options in &options_list {
            let first = engine().parse_markdown(&text, options);
            check_document(&text, &first);
            let second = engine().parse_markdown(&text, options);
            assert_eq!(
                format!("{first:?}"),
                format!("{second:?}"),
                "parse is not deterministic for case {case}, input {text:?}"
            );
        }
    }
}

#[test]
fn pathological_repetition_terminates_with_bounded_output() {
    let cases: &[(&str, usize)] = &[
        ("<details>", 400),
        ("<details><summary>s", 300),
        ("</details>", 400),
        ("<summary>", 400),
        ("<pre>", 400),
        ("<!--", 400),
        ("<![CDATA[", 400),
        ("```", 400),
        ("$$", 400),
        ("\\(", 400),
        ("\\[", 400),
        ("[", 2000),
        ("`", 2000),
        ("*", 2000),
        ("> ", 300),
        (">", 2000),
        ("- ", 300),
        ("    code\n", 200),
        ("\n", 2000),
        ("\u{200b}", 2000),
    ];
    for (token, repeat) in cases {
        let text = token.repeat(*repeat);
        for options in [
            ParseOptions::default(),
            ParseOptions {
                streaming: true,
                ..ParseOptions::default()
            },
        ] {
            let document = engine().parse_markdown(&text, &options);
            check_document(&text, &document);
            assert!(
                document.blocks.len() <= text.len() + 8,
                "block count {} exceeded input bytes {} for {token:?}",
                document.blocks.len(),
                text.len()
            );
        }
    }
}
