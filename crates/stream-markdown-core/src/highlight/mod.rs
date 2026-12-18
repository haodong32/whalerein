//! Pluggable syntax highlighting.
//!
//! The kernel never colours anything itself: hosts register highlighters, and
//! the dispatcher returns semantic spans. [`LanguageRegistry::with_enabled_features`]
//! is a convenience preset that registers only the lexers enabled by this
//! build's `lang-*` features; the bundled backend is rubricator, Pygments'
//! lexers compiled to Rust.

// `lang-lexer` only switches on the rubricator backend; on its own it compiles
// an unused module (and fails `-D warnings`), so require a language.
#[cfg(all(
    feature = "lang-lexer",
    not(any(
        feature = "lang-rust",
        feature = "lang-swift",
        feature = "lang-typescript",
        feature = "lang-javascript",
        feature = "lang-python",
        feature = "lang-go",
        feature = "lang-c",
        feature = "lang-cpp",
        feature = "lang-java",
        feature = "lang-kotlin",
        feature = "lang-bash",
        feature = "lang-json",
        feature = "lang-toml",
        feature = "lang-yaml",
        feature = "lang-html",
        feature = "lang-css",
        feature = "lang-sql",
        feature = "preset-common",
    ))
))]
compile_error!(
    "feature `lang-lexer` is internal; enable a `lang-*` feature (or `preset-common`) instead"
);

mod diff;
mod presets;
mod registry;

#[cfg(feature = "lang-lexer")]
mod rubricator;

pub use crate::cache::HighlightCacheStats;
pub use crate::ir::{HighlightKind, HighlightSpan};
pub use diff::DiffHighlighter;
pub use registry::{CustomHighlighter, LanguageRegistry};

#[cfg(feature = "lang-lexer")]
pub(crate) use rubricator::RubricatorHighlighter;

use crate::cache::HighlightCache;

/// Highlight one code block through the registry, recording cache statistics.
pub(crate) fn highlight_code_with(
    registry: &LanguageRegistry,
    code: &str,
    language: Option<&str>,
    cache: &mut HighlightCache,
) -> Vec<HighlightSpan> {
    registry.highlight_with_cache(code, language, cache)
}

#[cfg(test)]
mod tests {
    use super::{highlight_code_with, CustomHighlighter, HighlightKind, LanguageRegistry};
    use crate::cache::HighlightCache;
    use std::sync::Arc;

    #[test]
    fn dispatch_prefers_registered_custom_highlighter() {
        struct Upper;
        impl CustomHighlighter for Upper {
            fn highlight(&self, code: &str) -> Vec<crate::ir::HighlightSpan> {
                vec![crate::ir::HighlightSpan {
                    start: 0,
                    end: u32::try_from(code.len()).unwrap(),
                    kind: HighlightKind::Comment,
                }]
            }
        }
        let mut registry = LanguageRegistry::new();
        registry
            .register_custom("upper", &["up"], Arc::new(Upper))
            .expect("register");
        let mut cache = HighlightCache::new(4);
        let spans = highlight_code_with(&registry, "abc", Some("up"), &mut cache);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].end, 3);
        let stats = cache.stats();
        assert_eq!(stats.hits, 0);
        assert_eq!(stats.misses, 1);
        // A second identical lookup is served from the bounded cache.
        let again = highlight_code_with(&registry, "abc", Some("up"), &mut cache);
        assert_eq!(again, spans);
        assert_eq!(cache.stats().hits, 1);
    }
}
