//! Highlighting golden tests: registry, cache, UTF-8 offsets and every bundled
//! lexer.
//!
//! Most assertions are feature gated on `lang-*`/`preset-common`, so imports are
//! intentionally allowed to be unused in lexer-less builds.
#![allow(unused_imports)]

mod common;

use std::collections::HashSet;
use std::sync::Arc;

use common::*;
use stream_markdown_core::{
    CustomHighlighter, DiffHighlighter, HighlightKind, LanguageRegistry, MarkdownBlockKind,
    ParseOptions, StreamMarkdownEngine,
};

#[test]
fn the_kernel_ships_no_lexer_by_default() {
    let registry = LanguageRegistry::new();
    assert_eq!(registry.languages().count(), 0);
    assert_eq!(registry.canonical("rust"), None);
}

#[test]
fn custom_highlighters_are_pluggable_and_aliasable() {
    struct Shout;
    impl CustomHighlighter for Shout {
        fn highlight(&self, code: &str) -> Vec<stream_markdown_core::HighlightSpan> {
            vec![stream_markdown_core::HighlightSpan {
                start: 0,
                end: u32::try_from(code.len()).expect("len"),
                kind: HighlightKind::Comment,
            }]
        }
    }
    let mut registry = LanguageRegistry::new();
    registry
        .register_custom("diff", &["patch", "udiff"], Arc::new(DiffHighlighter))
        .expect("register diff");
    registry
        .register_custom("shout", &["loud"], Arc::new(Shout))
        .expect("register shout");
    let engine = StreamMarkdownEngine::new(registry);

    assert_eq!(engine.registry().canonical("patch"), Some("diff"));
    assert_eq!(engine.registry().canonical("UDIFF"), Some("diff"));
    assert_eq!(engine.registry().canonical("loud"), Some("shout"));
    assert_eq!(engine.registry().canonical("missing"), None);

    let spans = engine.highlight_code("+one\n-two\n", Some("udiff"));
    assert_eq!(
        spans.iter().map(|span| span.kind).collect::<Vec<_>>(),
        vec![HighlightKind::DiffAdd, HighlightKind::DiffDelete]
    );
    let spans = engine.highlight_code("anything", Some("LOUD"));
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].kind, HighlightKind::Comment);
}

#[test]
fn unknown_and_absent_languages_return_empty_spans_without_errors() {
    let engine = StreamMarkdownEngine::new(LanguageRegistry::new());
    assert!(engine
        .highlight_code("fn main() {}", Some("rust"))
        .is_empty());
    assert!(engine.highlight_code("fn main() {}", None).is_empty());
    assert!(engine.highlight_code("", Some("rust")).is_empty());
    assert_eq!(engine.cache_stats().lookups(), 0);
}

#[test]
#[cfg_attr(not(feature = "lang-rust"), ignore = "requires the lang-rust feature")]
fn unicode_offsets_are_utf8_bytes_and_never_overlap() {
    #[cfg(feature = "lang-rust")]
    {
        let engine = StreamMarkdownEngine::new(LanguageRegistry::with_enabled_features());
        let code = "// 注释 🚀\nfn greet_值() -> i32 { let x: u32 = 42; \"值 🚀\" }";
        let spans = engine.highlight_code(code, Some("rust"));
        assert!(!spans.is_empty());
        assert_spans_valid(code, &spans);
        assert!(
            spans
                .iter()
                .any(|span| !code[span.start as usize..span.end as usize].is_ascii()),
            "expected a multibyte span slice"
        );
        // A known comment span must slice exactly on the CJK/emoji text.
        let comment = spans
            .iter()
            .find(|span| span.kind == HighlightKind::Comment)
            .expect("comment span");
        // Pygments' comment token includes the line end; the slice still
        // starts at the `//` and covers the CJK/emoji text.
        assert_eq!(
            code[comment.start as usize..comment.end as usize].trim_end(),
            "// 注释 🚀"
        );
    }
}

#[test]
#[cfg_attr(not(feature = "lang-rust"), ignore = "requires the lang-rust feature")]
fn cache_records_hits_and_misses_per_language_and_code() {
    #[cfg(feature = "lang-rust")]
    {
        let engine = StreamMarkdownEngine::new(LanguageRegistry::with_enabled_features());
        let first = engine.highlight_code("fn main() {}", Some("rust"));
        assert!(!first.is_empty());
        assert_eq!(engine.cache_stats().misses, 1);
        let second = engine.highlight_code("fn main() {}", Some("rust"));
        assert_eq!(first, second);
        assert_eq!(engine.cache_stats().hits, 1);
        // Same code under an alias is the same cache entry.
        let third = engine.highlight_code("fn main() {}", Some("rs"));
        assert_eq!(first, third);
        assert_eq!(engine.cache_stats().hits, 2);
        // Different code is another miss.
        let other = engine.highlight_code("fn other() {}", Some("rust"));
        assert!(!other.is_empty());
        assert_eq!(engine.cache_stats().misses, 2);
        assert!((engine.cache_stats().hit_rate() - 0.5).abs() < f64::EPSILON);
        engine.reset_cache_stats();
        assert_eq!(engine.cache_stats().lookups(), 0);
    }
}

#[test]
#[cfg_attr(not(feature = "lang-rust"), ignore = "requires the lang-rust feature")]
fn parse_time_highlighting_respects_options() {
    #[cfg(feature = "lang-rust")]
    {
        let engine = StreamMarkdownEngine::new(LanguageRegistry::with_enabled_features());
        let source = "```rust\nfn main() {}\n```\n";
        let spans_of = |options: &ParseOptions| {
            let document = engine.parse_markdown(source, options);
            match &document.blocks[0].kind {
                MarkdownBlockKind::Code { spans, .. } => spans.clone(),
                other => panic!("expected code block, got {other:?}"),
            }
        };
        assert!(!spans_of(&ParseOptions::default()).is_empty());
        assert!(spans_of(&ParseOptions {
            enable_highlight: false,
            ..ParseOptions::default()
        })
        .is_empty());
        assert!(spans_of(&ParseOptions {
            enabled_languages: Some(vec!["python".to_string()]),
            ..ParseOptions::default()
        })
        .is_empty());
        assert!(!spans_of(&ParseOptions {
            enabled_languages: Some(vec!["rs".to_string()]),
            ..ParseOptions::default()
        })
        .is_empty());
        assert!(!spans_of(&ParseOptions {
            enabled_languages: Some(vec!["RUST".to_string()]),
            ..ParseOptions::default()
        })
        .is_empty());
        assert!(spans_of(&ParseOptions {
            max_highlight_bytes: 4,
            ..ParseOptions::default()
        })
        .is_empty());
    }
}

#[test]
#[cfg_attr(not(feature = "lang-rust"), ignore = "requires the lang-rust feature")]
fn oversized_code_blocks_skip_highlighting() {
    #[cfg(feature = "lang-rust")]
    {
        let engine = StreamMarkdownEngine::new(LanguageRegistry::with_enabled_features());
        let body = "fn main() {}\n".repeat(3_000);
        assert!(body.len() > 32_768);
        assert!(engine.highlight_code(&body, Some("rust")).is_empty());
        let source = format!("```rust\n{body}```\n");
        let document = engine.parse_markdown(&source, &ParseOptions::default());
        let code = document
            .blocks
            .iter()
            .find(|block| matches!(block.kind, MarkdownBlockKind::Code { .. }))
            .expect("code block");
        match &code.kind {
            MarkdownBlockKind::Code { spans, .. } => assert!(spans.is_empty()),
            _ => unreachable!(),
        }
    }
}

#[test]
#[cfg_attr(not(feature = "lang-rust"), ignore = "requires the lang-rust feature")]
fn engine_is_shareable_across_threads() {
    #[cfg(feature = "lang-rust")]
    {
        let engine = Arc::new(StreamMarkdownEngine::new(
            LanguageRegistry::with_enabled_features(),
        ));
        let options = ParseOptions {
            streaming: true,
            ..ParseOptions::default()
        };
        let mut handles = Vec::new();
        for worker in 0..4 {
            let engine = Arc::clone(&engine);
            let options = options.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..10 {
                    let document = engine.parse_markdown("```rust\nfn main() {}\n```\n", &options);
                    assert_arena_integrity(&document);
                    let spans = engine.highlight_code("fn main() {}", Some("rust"));
                    assert!(!spans.is_empty());
                }
                worker
            }));
        }
        for handle in handles {
            handle.join().expect("worker thread");
        }
    }
}

#[test]
#[cfg_attr(
    not(feature = "preset-common"),
    ignore = "requires the preset-common feature"
)]
fn every_bundled_language_highlights_typical_syntax() {
    #[cfg(feature = "preset-common")]
    {
        let mut registry = LanguageRegistry::with_enabled_features();
        registry
            .register_custom("diff", &["patch", "udiff"], Arc::new(DiffHighlighter))
            .expect("register diff");
        assert!(registry.languages().count() >= 18);
        let engine = StreamMarkdownEngine::new(registry);

        // Pygments token classes differ from tree-sitter captures in a few
        // intentional ways, so the required kinds are the ones the Pygments
        // lexers actually emit: JavaScript/TypeScript function declarations are
        // `Name` (unclassified), HTML/TSX attributes are `Name.Attribute`
        // (Property), YAML keys are tags, and JSON keys are tags.
        let cases: &[(&str, &str, &[HighlightKind])] = &[
            (
                "rust",
                "// 注释 🚀\nfn main() -> i32 { let x: u32 = 42; println!(\"值 🚀\"); x }",
                &[
                    HighlightKind::Comment,
                    HighlightKind::Keyword,
                    HighlightKind::Function,
                    HighlightKind::Type,
                    HighlightKind::String,
                    HighlightKind::Number,
                ],
            ),
            (
                "swift",
                "// 注释 🚀\nfunc greet(_ name: String) -> Int { let x = 42; let msg = \"值 🚀\"; return x }",
                &[
                    HighlightKind::Comment,
                    HighlightKind::Keyword,
                    HighlightKind::Type,
                    HighlightKind::Number,
                    HighlightKind::String,
                ],
            ),
            (
                "typescript",
                "// 注释 🚀\nfunction greet(name: string): number { const x: number = 42; const msg: string = \"值 🚀\"; return x + msg.length; }",
                &[
                    HighlightKind::Comment,
                    HighlightKind::Keyword,
                    HighlightKind::Type,
                    HighlightKind::Number,
                    HighlightKind::String,
                ],
            ),
            (
                "tsx",
                "// 注释 🚀\nconst App = () => <div className=\"card\">你好 🚀</div>;",
                &[
                    HighlightKind::Comment,
                    HighlightKind::Keyword,
                    HighlightKind::Tag,
                    HighlightKind::Property,
                    HighlightKind::String,
                ],
            ),
            (
                "javascript",
                "// 注释 🚀\nfunction greet(name) { const x = 42; return `hi ${name} 值 🚀`; }",
                &[
                    HighlightKind::Comment,
                    HighlightKind::Keyword,
                    HighlightKind::Number,
                    HighlightKind::String,
                ],
            ),
            (
                "python",
                "# 注释 🚀\ndef greet(name: str) -> int:\n    x = 42\n    msg = \"值 🚀\"\n    return x\n",
                &[
                    HighlightKind::Comment,
                    HighlightKind::Keyword,
                    HighlightKind::Function,
                    HighlightKind::Type,
                    HighlightKind::Number,
                    HighlightKind::String,
                ],
            ),
            (
                "go",
                "// 注释 🚀\npackage main\nfunc greet(name string) int { x := 42; msg := \"值 🚀\"; _ = msg; return x }",
                &[
                    HighlightKind::Comment,
                    HighlightKind::Keyword,
                    HighlightKind::Type,
                    HighlightKind::Number,
                    HighlightKind::String,
                ],
            ),
            (
                "c",
                "// 注释 🚀\n#include <stdio.h>\nint main(void) { int x = 42; const char *msg = \"值 🚀\"; (void)msg; return x; }",
                &[
                    HighlightKind::Comment,
                    HighlightKind::Keyword,
                    HighlightKind::Function,
                    HighlightKind::Type,
                    HighlightKind::Number,
                    HighlightKind::String,
                    HighlightKind::Attribute,
                ],
            ),
            (
                "cpp",
                "// 注释 🚀\n#include <string>\nclass Greeter { public: int greet(std::string name) { const char *msg = \"值 🚀\"; (void)msg; return 42; } };",
                &[
                    HighlightKind::Comment,
                    HighlightKind::Keyword,
                    HighlightKind::Type,
                    HighlightKind::Number,
                    HighlightKind::String,
                ],
            ),
            (
                "java",
                "// 注释 🚀\npublic class Greeter { public int greet(String name) { int x = 42; String msg = \"值 🚀\"; return x; } }",
                &[
                    HighlightKind::Comment,
                    HighlightKind::Keyword,
                    HighlightKind::Function,
                    HighlightKind::Type,
                    HighlightKind::Number,
                    HighlightKind::String,
                ],
            ),
            (
                "kotlin",
                "// 注释 🚀\nfun greet(name: String): Int { val x = 42; val msg = \"值 🚀\"; return x }",
                &[
                    HighlightKind::Comment,
                    HighlightKind::Keyword,
                    HighlightKind::Function,
                    HighlightKind::Type,
                    HighlightKind::Number,
                    HighlightKind::String,
                ],
            ),
            (
                "bash",
                "#!/bin/bash\n# 注释 🚀\ngreet() { local x=42; echo \"hi $1 值 🚀\"; }",
                &[
                    HighlightKind::Comment,
                    HighlightKind::String,
                    HighlightKind::Variable,
                ],
            ),
            (
                "json",
                "{\"name\": \"值 🚀\", \"count\": 42, \"ok\": true}",
                &[
                    HighlightKind::String,
                    HighlightKind::Number,
                    HighlightKind::Constant,
                    HighlightKind::Tag,
                ],
            ),
            (
                "toml",
                "# 注释 🚀\n[package]\nname = \"value 🚀\"\ncount = 42\n",
                &[
                    HighlightKind::Comment,
                    HighlightKind::Keyword,
                    HighlightKind::String,
                    HighlightKind::Number,
                ],
            ),
            (
                "yaml",
                "# 注释 🚀\nname: 值 🚀\ncount: 42\nok: true\n",
                &[
                    HighlightKind::Comment,
                    HighlightKind::Tag,
                    HighlightKind::Constant,
                ],
            ),
            (
                "html",
                "<!-- 注释 🚀 -->\n<div class=\"card 值\">你好 🚀</div>",
                &[
                    HighlightKind::Comment,
                    HighlightKind::Tag,
                    HighlightKind::Property,
                    HighlightKind::String,
                ],
            ),
            (
                "css",
                "/* 注释 🚀 */\n.card { color: #fff; margin: 42px; content: \"值 🚀\"; }",
                &[
                    HighlightKind::Comment,
                    HighlightKind::Keyword,
                    HighlightKind::Type,
                    HighlightKind::String,
                    HighlightKind::Number,
                ],
            ),
            (
                "sql",
                "-- comment\nSELECT id, name FROM users WHERE age > 42; /* 注释 🚀 */",
                &[
                    HighlightKind::Keyword,
                    HighlightKind::Number,
                    HighlightKind::Comment,
                ],
            ),
            (
                "diff",
                "@@ -1,2 +1,2 @@\n-old 旧 🚀\n+new 新 🚀\n context",
                &[
                    HighlightKind::DiffHunk,
                    HighlightKind::DiffDelete,
                    HighlightKind::DiffAdd,
                ],
            ),
        ];

        for (language, code, required) in cases {
            assert!(
                engine.registry().canonical(language).is_some(),
                "{language} is not registered"
            );
            let spans = engine.highlight_code(code, Some(language));
            assert!(!spans.is_empty(), "{language}: produced no spans");
            assert_spans_valid(code, &spans);
            let kinds: HashSet<HighlightKind> = spans.iter().map(|span| span.kind).collect();
            for required_kind in *required {
                assert!(
                    kinds.contains(required_kind),
                    "{language}: missing {required_kind:?}, got {kinds:?}"
                );
            }
            assert!(
                spans
                    .iter()
                    .any(|span| !code[span.start as usize..span.end as usize].is_ascii()),
                "{language}: no span covers multibyte text"
            );
        }
    }
}

#[test]
#[cfg_attr(
    not(feature = "preset-common"),
    ignore = "requires the preset-common feature"
)]
fn aliases_resolve_to_their_canonical_language() {
    #[cfg(feature = "preset-common")]
    {
        let registry = LanguageRegistry::with_enabled_features();
        let cases = [
            ("rs", "rust"),
            ("ts", "typescript"),
            ("js", "javascript"),
            ("jsx", "javascript"),
            ("py", "python"),
            ("golang", "go"),
            ("h", "c"),
            ("c++", "cpp"),
            ("cc", "cpp"),
            ("kt", "kotlin"),
            ("sh", "bash"),
            ("shell", "bash"),
            ("yml", "yaml"),
            ("htm", "html"),
            ("mysql", "sql"),
            ("postgresql", "sql"),
            ("typescriptreact", "tsx"),
        ];
        for (alias, canonical) in cases {
            assert_eq!(
                registry.canonical(alias),
                Some(canonical),
                "alias {alias} should resolve to {canonical}"
            );
        }
    }
}
