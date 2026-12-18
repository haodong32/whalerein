//! Convenience presets that register the lexers enabled by Cargo features.
//!
//! The default feature set enables no language at all: the kernel is fully
//! pluggable and a host that wants highlighting opts into the `lang-*`
//! features it ships. WhaleRein enables `preset-common` (all 17 bundled
//! languages plus `tsx`) in `crates/core`.

#[cfg(feature = "lang-lexer")]
use std::sync::Arc;

use super::LanguageRegistry;
#[cfg(feature = "lang-lexer")]
use super::RubricatorHighlighter;

impl LanguageRegistry {
    /// Registry containing every language enabled by this build's features.
    ///
    /// With the default feature set this is empty: the kernel ships no lexer.
    /// Registration uses the canonical id, the rubricator lexer name and the
    /// alias list from the migration table; a lexer missing from the build is
    /// skipped rather than panicking, because this convenience constructor
    /// cannot fail (the FFI stores the engine in a process-wide `OnceLock`).
    /// The crate's tests assert that every bundled language highlights end to
    /// end, so a missing feature fails CI instead of silently degrading.
    pub fn with_enabled_features() -> Self {
        #[allow(unused_mut)]
        let mut registry = Self::new();

        #[cfg(feature = "lang-rust")]
        register(&mut registry, "rust", "Rust", &["rs"]);

        #[cfg(feature = "lang-swift")]
        register(&mut registry, "swift", "Swift", &["swiftlang"]);

        #[cfg(feature = "lang-typescript")]
        {
            register(&mut registry, "typescript", "TypeScript", &["ts"]);
            // TSX is part of the TypeScript feature because today's
            // `canonical("typescriptreact")` resolves to `tsx`.
            register(&mut registry, "tsx", "TSX", &["typescriptreact"]);
        }

        #[cfg(feature = "lang-javascript")]
        register(
            &mut registry,
            "javascript",
            // The JSX lexer is a superset of JavaScript, matching the tree-sitter
            // build where the `jsx` alias shared the JavaScript grammar.
            "jsx",
            &["js", "jsx", "mjs", "cjs"],
        );

        #[cfg(feature = "lang-python")]
        register(&mut registry, "python", "Python", &["py", "python3"]);

        #[cfg(feature = "lang-go")]
        register(&mut registry, "go", "Go", &["golang"]);

        #[cfg(feature = "lang-c")]
        register(&mut registry, "c", "C", &["h"]);

        #[cfg(feature = "lang-cpp")]
        register(&mut registry, "cpp", "C++", &["c++", "cc", "cxx", "hpp"]);

        #[cfg(feature = "lang-java")]
        register(&mut registry, "java", "Java", &["jav"]);

        #[cfg(feature = "lang-kotlin")]
        register(&mut registry, "kotlin", "Kotlin", &["kt", "kts"]);

        #[cfg(feature = "lang-bash")]
        register(&mut registry, "bash", "Bash", &["sh", "shell", "zsh"]);

        #[cfg(feature = "lang-json")]
        register(&mut registry, "json", "JSON", &["jsonc"]);

        #[cfg(feature = "lang-toml")]
        register(&mut registry, "toml", "TOML", &[]);

        #[cfg(feature = "lang-yaml")]
        register(&mut registry, "yaml", "YAML", &["yml"]);

        #[cfg(feature = "lang-html")]
        register(&mut registry, "html", "HTML", &["htm"]);

        #[cfg(feature = "lang-css")]
        register(&mut registry, "css", "CSS", &[]);

        #[cfg(feature = "lang-sql")]
        register(
            &mut registry,
            "sql",
            "SQL",
            &["mysql", "postgres", "postgresql", "sqlite", "plsql"],
        );

        registry
    }
}

/// Register one bundled lexer, ignoring the (statically impossible) collision.
#[cfg(feature = "lang-lexer")]
fn register(registry: &mut LanguageRegistry, id: &str, lexer: &str, aliases: &[&str]) {
    if let Some(highlighter) = RubricatorHighlighter::new(lexer) {
        let _ = registry.register_custom(id, aliases, Arc::new(highlighter));
    }
}

#[cfg(test)]
mod tests {
    use super::LanguageRegistry;

    #[test]
    fn default_features_register_no_language() {
        let registry = LanguageRegistry::with_enabled_features();
        if cfg!(not(any(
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
            feature = "lang-sql"
        ))) {
            assert_eq!(registry.languages().count(), 0);
        }
    }
}
