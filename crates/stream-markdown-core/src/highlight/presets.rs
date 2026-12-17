//! Convenience presets that register the grammars enabled by Cargo features.
//!
//! The default feature set enables no grammar at all: the kernel is fully
//! pluggable and a host that wants highlighting opts into the `lang-*`
//! features it ships. WhaleRein enables `preset-common` (all 17 bundled
//! languages) in `crates/core`.

#[allow(unused_imports)]
use super::{LanguageRegistry, TreeSitterLanguageSpec};

impl LanguageRegistry {
    /// Registry containing every grammar enabled by this build's features.
    ///
    /// With the default feature set this is empty: the kernel ships no grammar.
    /// Registration of a broken query is skipped rather than panicking, because
    /// this convenience constructor cannot fail (the FFI stores the engine in a
    /// process-wide `OnceLock`); the crate's tests assert that every bundled
    /// grammar highlights end to end.
    pub fn with_enabled_features() -> Self {
        #[allow(unused_mut)]
        let mut registry = Self::new();

        #[cfg(feature = "lang-rust")]
        {
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "rust",
                aliases: &["rs"],
                language: tree_sitter_rust::LANGUAGE.into(),
                highlights_query: tree_sitter_rust::HIGHLIGHTS_QUERY,
                injections_query: tree_sitter_rust::INJECTIONS_QUERY,
                locals_query: "",
            });
        }

        #[cfg(feature = "lang-swift")]
        {
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "swift",
                aliases: &["swiftlang"],
                language: tree_sitter_swift::LANGUAGE.into(),
                highlights_query: tree_sitter_swift::HIGHLIGHTS_QUERY,
                injections_query: tree_sitter_swift::INJECTIONS_QUERY,
                locals_query: tree_sitter_swift::LOCALS_QUERY,
            });
        }

        #[cfg(feature = "lang-typescript")]
        {
            // The TypeScript crate only ships a TypeScript-specific supplement;
            // the JavaScript grammar's query supplies the shared syntax
            // (comments, keywords, strings, numbers) that TypeScript inherits.
            let mut query = String::new();
            query.push_str(tree_sitter_typescript::HIGHLIGHTS_QUERY);
            query.push('\n');
            if cfg!(feature = "lang-javascript") {
                query.push_str(tree_sitter_javascript::HIGHLIGHT_QUERY);
            } else {
                query.push_str(FALLBACK_TYPESCRIPT_QUERY);
            }
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "typescript",
                aliases: &["ts"],
                language: tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                highlights_query: &query,
                injections_query: "",
                locals_query: tree_sitter_typescript::LOCALS_QUERY,
            });
            // TSX additionally understands JSX nodes.
            let mut tsx_query = query;
            if cfg!(feature = "lang-javascript") {
                tsx_query.push('\n');
                tsx_query.push_str(tree_sitter_javascript::JSX_HIGHLIGHT_QUERY);
            }
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "tsx",
                aliases: &["typescriptreact"],
                language: tree_sitter_typescript::LANGUAGE_TSX.into(),
                highlights_query: &tsx_query,
                injections_query: "",
                locals_query: tree_sitter_typescript::LOCALS_QUERY,
            });
        }

        #[cfg(feature = "lang-javascript")]
        {
            // The JavaScript grammar parses JSX natively; the grammar crate
            // ships its JSX captures in a second query file, so concatenate.
            let mut query = String::with_capacity(
                tree_sitter_javascript::HIGHLIGHT_QUERY.len()
                    + tree_sitter_javascript::JSX_HIGHLIGHT_QUERY.len()
                    + 1,
            );
            query.push_str(tree_sitter_javascript::HIGHLIGHT_QUERY);
            query.push('\n');
            query.push_str(tree_sitter_javascript::JSX_HIGHLIGHT_QUERY);
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "javascript",
                aliases: &["js", "jsx", "mjs", "cjs"],
                language: tree_sitter_javascript::LANGUAGE.into(),
                highlights_query: &query,
                injections_query: tree_sitter_javascript::INJECTIONS_QUERY,
                locals_query: tree_sitter_javascript::LOCALS_QUERY,
            });
        }

        #[cfg(feature = "lang-python")]
        {
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "python",
                aliases: &["py", "python3"],
                language: tree_sitter_python::LANGUAGE.into(),
                highlights_query: tree_sitter_python::HIGHLIGHTS_QUERY,
                injections_query: "",
                locals_query: "",
            });
        }

        #[cfg(feature = "lang-go")]
        {
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "go",
                aliases: &["golang"],
                language: tree_sitter_go::LANGUAGE.into(),
                highlights_query: tree_sitter_go::HIGHLIGHTS_QUERY,
                injections_query: "",
                locals_query: "",
            });
        }

        #[cfg(feature = "lang-c")]
        {
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "c",
                aliases: &["h"],
                language: tree_sitter_c::LANGUAGE.into(),
                highlights_query: tree_sitter_c::HIGHLIGHT_QUERY,
                injections_query: "",
                locals_query: "",
            });
        }

        #[cfg(feature = "lang-cpp")]
        {
            // The C++ crate's packaged query only covers C++-specific syntax;
            // concatenating the C query highlights the C subset it inherits
            // (comments, literals, preprocessor directives).
            let mut query = String::new();
            query.push_str(tree_sitter_cpp::HIGHLIGHT_QUERY);
            query.push('\n');
            if cfg!(feature = "lang-c") {
                query.push_str(tree_sitter_c::HIGHLIGHT_QUERY);
            } else {
                query.push_str(FALLBACK_C_QUERY);
            }
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "cpp",
                aliases: &["c++", "cc", "cxx", "hpp"],
                language: tree_sitter_cpp::LANGUAGE.into(),
                highlights_query: &query,
                injections_query: "",
                locals_query: "",
            });
        }

        #[cfg(feature = "lang-java")]
        {
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "java",
                aliases: &["jav"],
                language: tree_sitter_java::LANGUAGE.into(),
                highlights_query: tree_sitter_java::HIGHLIGHTS_QUERY,
                injections_query: "",
                locals_query: "",
            });
        }

        #[cfg(feature = "lang-kotlin")]
        {
            // tree-sitter-kotlin pins tree-sitter 0.20 and ships no packaged
            // query; tree-sitter-kotlin-sg is the maintained fork that does.
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "kotlin",
                aliases: &["kt", "kts"],
                language: tree_sitter_kotlin_sg::LANGUAGE.into(),
                highlights_query: tree_sitter_kotlin_sg::HIGHLIGHTS_QUERY,
                injections_query: "",
                locals_query: "",
            });
        }

        #[cfg(feature = "lang-bash")]
        {
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "bash",
                aliases: &["sh", "shell", "zsh"],
                language: tree_sitter_bash::LANGUAGE.into(),
                highlights_query: tree_sitter_bash::HIGHLIGHT_QUERY,
                injections_query: "",
                locals_query: "",
            });
        }

        #[cfg(feature = "lang-json")]
        {
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "json",
                aliases: &["jsonc"],
                language: tree_sitter_json::LANGUAGE.into(),
                highlights_query: tree_sitter_json::HIGHLIGHTS_QUERY,
                injections_query: "",
                locals_query: "",
            });
        }

        #[cfg(feature = "lang-toml")]
        {
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "toml",
                aliases: &[],
                language: tree_sitter_toml_ng::LANGUAGE.into(),
                highlights_query: tree_sitter_toml_ng::HIGHLIGHTS_QUERY,
                injections_query: "",
                locals_query: "",
            });
        }

        #[cfg(feature = "lang-yaml")]
        {
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "yaml",
                aliases: &["yml"],
                language: tree_sitter_yaml::LANGUAGE.into(),
                highlights_query: tree_sitter_yaml::HIGHLIGHTS_QUERY,
                injections_query: "",
                locals_query: "",
            });
        }

        #[cfg(feature = "lang-html")]
        {
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "html",
                aliases: &["htm"],
                language: tree_sitter_html::LANGUAGE.into(),
                highlights_query: tree_sitter_html::HIGHLIGHTS_QUERY,
                injections_query: tree_sitter_html::INJECTIONS_QUERY,
                locals_query: "",
            });
        }

        #[cfg(feature = "lang-css")]
        {
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "css",
                aliases: &[],
                language: tree_sitter_css::LANGUAGE.into(),
                highlights_query: tree_sitter_css::HIGHLIGHTS_QUERY,
                injections_query: "",
                locals_query: "",
            });
        }

        #[cfg(feature = "lang-sql")]
        {
            // `tree-sitter-sql` on crates.io is a 0.0.2 placeholder;
            // tree-sitter-sequel is the maintained grammar under that name.
            let _ = registry.register_tree_sitter(TreeSitterLanguageSpec {
                id: "sql",
                aliases: &["mysql", "postgres", "postgresql", "sqlite", "plsql"],
                language: tree_sitter_sequel::LANGUAGE.into(),
                highlights_query: tree_sitter_sequel::HIGHLIGHTS_QUERY,
                injections_query: "",
                locals_query: "",
            });
        }

        registry
    }
}

/// Minimal TypeScript query used when `lang-javascript` is not enabled but
/// `lang-typescript` is. Keeps the preset usable with a single language feature.
#[cfg(feature = "lang-typescript")]
const FALLBACK_TYPESCRIPT_QUERY: &str = r#"
(comment) @comment
[
  "function"
  "const"
  "let"
  "var"
  "class"
  "interface"
  "import"
  "export"
  "return"
  "if"
  "else"
  "for"
  "while"
] @keyword
(string) @string
(template_string) @string
(number) @number
(function_declaration name: (identifier) @function)
(class_declaration name: (type_identifier) @type)
(type_identifier) @type
"#;

/// Minimal C query used when `lang-c` is not enabled but `lang-cpp` is.
#[cfg(feature = "lang-cpp")]
const FALLBACK_C_QUERY: &str = r#"
(comment) @comment
(string_literal) @string
(char_literal) @string
(number_literal) @number
[
  "if"
  "else"
  "for"
  "while"
  "return"
  "struct"
  "enum"
  "typedef"
  "static"
  "const"
  "void"
  "int"
  "char"
] @keyword
(type_identifier) @type
"#;

#[cfg(test)]
mod tests {
    use super::LanguageRegistry;

    #[test]
    fn default_features_register_no_grammar() {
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
