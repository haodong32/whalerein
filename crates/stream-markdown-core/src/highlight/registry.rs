//! Pluggable syntax highlighting: the registry that maps language ids and
//! aliases onto [`CustomHighlighter`] implementations.

use std::collections::HashMap;
use std::sync::Arc;

use xxhash_rust::xxh3::xxh3_64;

use crate::cache::HighlightCache;
use crate::ir::HighlightSpan;
use crate::StreamMarkdownError;

/// A syntax highlighter registered by the host.
///
/// The kernel ships no language engine; [`LanguageRegistry::with_enabled_features`]
/// registers the bundled rubricator (Pygments lexer) highlighters, and hosts can
/// add their own implementations such as [`crate::DiffHighlighter`].
pub trait CustomHighlighter: Send + Sync {
    /// Produce highlight spans for one code block.
    fn highlight(&self, code: &str) -> Vec<HighlightSpan>;
}

struct CustomEntry {
    id: String,
    highlighter: Arc<dyn CustomHighlighter>,
}

/// Registry of the languages a host allows the kernel to highlight.
///
/// The kernel ships no lexer: every language is registered by the host, or by
/// `LanguageRegistry::with_enabled_features()` when a `lang-*` feature is on.
#[derive(Clone, Default)]
pub struct LanguageRegistry {
    custom: HashMap<String, Arc<CustomEntry>>,
    aliases: HashMap<String, String>,
}

impl LanguageRegistry {
    /// An empty registry: the kernel ships no built-in language.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a custom highlighter under `id` plus aliases.
    pub fn register_custom(
        &mut self,
        id: &str,
        aliases: &[&str],
        highlighter: Arc<dyn CustomHighlighter>,
    ) -> Result<(), StreamMarkdownError> {
        let id = normalize_id(id, "highlighter")?;
        let aliases: Vec<String> = aliases
            .iter()
            .map(|alias| alias.trim().to_ascii_lowercase())
            .collect();
        self.ensure_free(&id, &aliases)?;
        self.aliases.insert(id.clone(), id.clone());
        for alias in &aliases {
            self.aliases.insert(alias.clone(), id.clone());
        }
        self.custom
            .insert(id.clone(), Arc::new(CustomEntry { id, highlighter }));
        Ok(())
    }

    /// Canonical id for a language id or alias (case insensitive).
    pub fn canonical(&self, language: &str) -> Option<&str> {
        let normalized = language.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return None;
        }
        if let Some(entry) = self.custom.get(&normalized) {
            return Some(entry.id.as_str());
        }
        self.aliases.get(&normalized).map(String::as_str)
    }

    /// Names of every registered language and custom highlighter.
    pub fn languages(&self) -> impl Iterator<Item = &str> {
        self.custom.keys().map(String::as_str)
    }

    /// Aliases registered for a canonical language id.
    pub fn aliases_of(&self, language: &str) -> impl Iterator<Item = &str> {
        let canonical = self.canonical(language).map(str::to_owned);
        self.aliases.iter().filter_map(move |(alias, id)| {
            if Some(id.as_str()) == canonical.as_deref() && alias != id {
                Some(alias.as_str())
            } else {
                None
            }
        })
    }

    /// Highlight code through the cache, recording hit/miss statistics.
    pub(crate) fn highlight_with_cache(
        &self,
        code: &str,
        language: Option<&str>,
        cache: &mut HighlightCache,
    ) -> Vec<HighlightSpan> {
        let Some(language) = language else {
            return Vec::new();
        };
        let Some(canonical) = self.canonical(language) else {
            return Vec::new();
        };
        let key = (canonical.to_string(), xxh3_64(code.as_bytes()));
        if let Some(spans) = cache.get(&key) {
            return spans.to_vec();
        }
        let spans = self
            .custom
            .get(canonical)
            .map(|entry| entry.highlighter.highlight(code))
            .unwrap_or_default();
        cache.insert(key, spans.clone());
        spans
    }

    fn ensure_free(&self, id: &str, aliases: &[String]) -> Result<(), StreamMarkdownError> {
        if self.custom.contains_key(id) {
            return Err(StreamMarkdownError::InvalidRegistration(format!(
                "language {id} is already registered"
            )));
        }
        if let Some(owner) = self.aliases.get(id) {
            if owner.as_str() != id {
                return Err(StreamMarkdownError::InvalidRegistration(format!(
                    "language {id} is already an alias of {owner}"
                )));
            }
        }
        for alias in aliases {
            if alias.is_empty() {
                return Err(StreamMarkdownError::InvalidRegistration(
                    "alias must not be empty".to_string(),
                ));
            }
            if self.custom.contains_key(alias) {
                return Err(StreamMarkdownError::InvalidRegistration(format!(
                    "alias {alias} collides with a registered language"
                )));
            }
            if let Some(existing) = self.aliases.get(alias) {
                if existing != id {
                    return Err(StreamMarkdownError::InvalidRegistration(format!(
                        "alias {alias} is already registered"
                    )));
                }
            }
        }
        Ok(())
    }
}

fn normalize_id(id: &str, what: &str) -> Result<String, StreamMarkdownError> {
    let normalized = id.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err(StreamMarkdownError::InvalidRegistration(format!(
            "{what} id must not be empty"
        )));
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::LanguageRegistry;
    use crate::ir::HighlightKind;
    use crate::StreamMarkdownError;

    #[test]
    fn empty_id_is_rejected() {
        let mut registry = LanguageRegistry::new();
        let error = registry
            .register_custom("   ", &[], std::sync::Arc::new(crate::DiffHighlighter))
            .expect_err("empty id");
        assert!(matches!(error, StreamMarkdownError::InvalidRegistration(_)));
    }

    #[test]
    fn empty_alias_is_rejected() {
        let mut registry = LanguageRegistry::new();
        let error = registry
            .register_custom("x", &[" "], std::sync::Arc::new(crate::DiffHighlighter))
            .expect_err("empty alias");
        assert!(matches!(error, StreamMarkdownError::InvalidRegistration(_)));
    }

    #[test]
    fn duplicate_ids_and_aliases_are_rejected() {
        let mut registry = LanguageRegistry::new();
        registry
            .register_custom("a", &["alpha"], std::sync::Arc::new(crate::DiffHighlighter))
            .expect("register");
        assert!(matches!(
            registry.register_custom("a", &[], std::sync::Arc::new(crate::DiffHighlighter)),
            Err(StreamMarkdownError::InvalidRegistration(_))
        ));
        assert!(matches!(
            registry.register_custom("b", &["alpha"], std::sync::Arc::new(crate::DiffHighlighter)),
            Err(StreamMarkdownError::InvalidRegistration(_))
        ));
        assert!(matches!(
            registry.register_custom("b", &["a"], std::sync::Arc::new(crate::DiffHighlighter)),
            Err(StreamMarkdownError::InvalidRegistration(_))
        ));
    }

    #[test]
    fn whitespace_padded_aliases_are_normalized_once() {
        let mut registry = LanguageRegistry::new();
        registry
            .register_custom("x", &[" y "], std::sync::Arc::new(crate::DiffHighlighter))
            .expect("register");
        assert_eq!(registry.canonical("y"), Some("x"));
        assert_eq!(registry.canonical("  Y "), Some("x"));
        // The trimmed alias must also block a second registration.
        assert!(matches!(
            registry.register_custom("z", &["y"], std::sync::Arc::new(crate::DiffHighlighter)),
            Err(StreamMarkdownError::InvalidRegistration(_))
        ));
    }

    #[test]
    fn canonical_id_cannot_steal_an_existing_alias() {
        let mut registry = LanguageRegistry::new();
        registry
            .register_custom(
                "diff",
                &["patch"],
                std::sync::Arc::new(crate::DiffHighlighter),
            )
            .expect("register");
        assert!(matches!(
            registry.register_custom("patch", &[], std::sync::Arc::new(crate::DiffHighlighter)),
            Err(StreamMarkdownError::InvalidRegistration(_))
        ));
        assert_eq!(registry.canonical("patch"), Some("diff"));
        assert_eq!(
            registry.aliases_of("diff").collect::<Vec<_>>(),
            vec!["patch"]
        );
    }

    #[test]
    fn canonical_resolves_aliases_case_insensitively() {
        let mut registry = LanguageRegistry::new();
        registry
            .register_custom(
                "diff",
                &["patch"],
                std::sync::Arc::new(crate::DiffHighlighter),
            )
            .expect("register");
        assert_eq!(registry.canonical("diff"), Some("diff"));
        assert_eq!(registry.canonical("  PATCH "), Some("diff"));
        assert_eq!(registry.canonical("Diff"), Some("diff"));
        assert_eq!(registry.canonical(""), None);
        assert_eq!(registry.canonical("missing"), None);
        assert_eq!(registry.languages().count(), 1);
        let aliases: Vec<&str> = registry.aliases_of("diff").collect();
        assert_eq!(aliases, vec!["patch"]);
        assert_eq!(registry.aliases_of("missing").count(), 0);
    }

    #[test]
    fn unknown_languages_yield_no_spans() {
        let mut registry = LanguageRegistry::new();
        registry
            .register_custom("diff", &[], std::sync::Arc::new(crate::DiffHighlighter))
            .expect("register");
        let mut cache = crate::cache::HighlightCache::new(4);
        assert!(registry
            .highlight_with_cache("+ x", Some("nope"), &mut cache)
            .is_empty());
        assert!(registry
            .highlight_with_cache("+ x", None, &mut cache)
            .is_empty());
        let spans = registry.highlight_with_cache("+ x", Some("DIFF"), &mut cache);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].kind, HighlightKind::DiffAdd);
    }
}
