//! Pluggable syntax highlighting: the registry and the tree-sitter dispatcher.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};
use xxhash_rust::xxh3::xxh3_64;

use crate::cache::HighlightCache;
use crate::ir::{HighlightKind, HighlightSpan};
use crate::StreamMarkdownError;

/// A custom, non-tree-sitter highlighter such as the built-in diff highlighter.
pub trait CustomHighlighter: Send + Sync {
    /// Produce highlight spans for one code block.
    fn highlight(&self, code: &str) -> Vec<HighlightSpan>;
}

/// Description of one external tree-sitter language.
pub struct TreeSitterLanguageSpec<'a> {
    /// Canonical language id, e.g. `rust`.
    pub id: &'a str,
    /// Additional ids that resolve to this language.
    pub aliases: &'a [&'a str],
    /// Compiled tree-sitter language.
    pub language: tree_sitter::Language,
    /// Highlights query source.
    pub highlights_query: &'a str,
    /// Injections query source, may be empty.
    pub injections_query: &'a str,
    /// Locals query source, may be empty.
    pub locals_query: &'a str,
}

/// Capture names recognised by the kernel, in `HighlightKind` priority order.
///
/// `tree-sitter-highlight` maps every query capture onto the recognized name
/// with the longest matching dot-separated prefix, so specific entries such as
/// `function.method` must be present to win over their shorter parents.
const RECOGNIZED_CAPTURES: &[(&str, HighlightKind)] = &[
    ("keyword", HighlightKind::Keyword),
    ("conditional", HighlightKind::Keyword),
    ("repeat", HighlightKind::Keyword),
    ("exception", HighlightKind::Keyword),
    ("storageclass", HighlightKind::Keyword),
    ("include", HighlightKind::Keyword),
    ("import", HighlightKind::Keyword),
    ("modifier", HighlightKind::Keyword),
    ("qualifier", HighlightKind::Keyword),
    ("type", HighlightKind::Type),
    ("type.builtin", HighlightKind::Type),
    ("constructor", HighlightKind::Type),
    ("module", HighlightKind::Type),
    ("namespace", HighlightKind::Type),
    ("function.method", HighlightKind::Method),
    ("method", HighlightKind::Method),
    ("function", HighlightKind::Function),
    ("function.macro", HighlightKind::Function),
    ("property", HighlightKind::Property),
    ("variable.member", HighlightKind::Property),
    ("field", HighlightKind::Property),
    ("variable.parameter", HighlightKind::Parameter),
    ("parameter", HighlightKind::Parameter),
    ("variable", HighlightKind::Variable),
    ("variable.builtin", HighlightKind::Variable),
    ("label", HighlightKind::Variable),
    ("string.escape", HighlightKind::Escape),
    ("escape", HighlightKind::Escape),
    ("string", HighlightKind::String),
    ("character", HighlightKind::String),
    ("number", HighlightKind::Number),
    ("float", HighlightKind::Number),
    ("constant", HighlightKind::Constant),
    ("constant.builtin", HighlightKind::Constant),
    ("boolean", HighlightKind::Constant),
    ("comment", HighlightKind::Comment),
    ("comment.documentation", HighlightKind::Comment),
    ("operator", HighlightKind::Operator),
    ("punctuation", HighlightKind::Punctuation),
    ("delimiter", HighlightKind::Punctuation),
    ("attribute", HighlightKind::Attribute),
    ("tag", HighlightKind::Tag),
    ("diff.add", HighlightKind::DiffAdd),
    ("diff.delete", HighlightKind::DiffDelete),
    ("diff.hunk", HighlightKind::DiffHunk),
];

fn highlight_kind(index: usize) -> Option<HighlightKind> {
    RECOGNIZED_CAPTURES.get(index).map(|(_, kind)| *kind)
}

thread_local! {
    /// Per-thread `tree_sitter_highlight::Highlighter` reuse: no locks and no
    /// repeated allocation on the hot parsing path.
    static HIGHLIGHTER: RefCell<Highlighter> = RefCell::new(Highlighter::new());
}

struct TreeSitterEntry {
    id: String,
    config: Arc<HighlightConfiguration>,
}

struct CustomEntry {
    id: String,
    highlighter: Arc<dyn CustomHighlighter>,
}

/// Registry of the languages a host allows the kernel to highlight.
///
/// The kernel ships no grammar: every language is registered by the host, or by
/// `LanguageRegistry::with_enabled_features()` when a `lang-*` feature is on.
#[derive(Clone, Default)]
pub struct LanguageRegistry {
    languages: HashMap<String, Arc<TreeSitterEntry>>,
    custom: HashMap<String, Arc<CustomEntry>>,
    aliases: HashMap<String, String>,
}

impl LanguageRegistry {
    /// An empty registry: the kernel ships no built-in grammar.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a tree-sitter language and its aliases.
    ///
    /// The highlight configuration is compiled exactly once and shared through
    /// an `Arc`, so highlighting from many threads is lock free.
    pub fn register_tree_sitter(
        &mut self,
        spec: TreeSitterLanguageSpec<'_>,
    ) -> Result<(), StreamMarkdownError> {
        let id = normalize_id(spec.id, "language")?;
        self.ensure_free(&id, spec.aliases)?;
        let highlights_query = sanitize_highlights_query(spec.highlights_query);
        let mut config = HighlightConfiguration::new(
            spec.language,
            id.clone(),
            &highlights_query,
            spec.injections_query,
            spec.locals_query,
        )
        .map_err(|error| StreamMarkdownError::HighlightConfiguration {
            language: id.clone(),
            reason: error.to_string(),
        })?;
        let names: Vec<&str> = RECOGNIZED_CAPTURES.iter().map(|(name, _)| *name).collect();
        config.configure(&names);
        self.aliases.insert(id.clone(), id.clone());
        for alias in spec.aliases {
            self.aliases.insert(alias.to_ascii_lowercase(), id.clone());
        }
        self.languages.insert(
            id.clone(),
            Arc::new(TreeSitterEntry {
                id,
                config: Arc::new(config),
            }),
        );
        Ok(())
    }

    /// Register a custom highlighter under `id` plus aliases.
    pub fn register_custom(
        &mut self,
        id: &str,
        aliases: &[&str],
        highlighter: Arc<dyn CustomHighlighter>,
    ) -> Result<(), StreamMarkdownError> {
        let id = normalize_id(id, "highlighter")?;
        self.ensure_free(&id, aliases)?;
        self.aliases.insert(id.clone(), id.clone());
        for alias in aliases {
            self.aliases.insert(alias.to_ascii_lowercase(), id.clone());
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
        if let Some(entry) = self.languages.get(&normalized) {
            return Some(entry.id.as_str());
        }
        if let Some(entry) = self.custom.get(&normalized) {
            return Some(entry.id.as_str());
        }
        self.aliases.get(&normalized).map(String::as_str)
    }

    /// Names of every registered language and custom highlighter.
    pub fn languages(&self) -> impl Iterator<Item = &str> {
        self.languages
            .keys()
            .chain(self.custom.keys())
            .map(String::as_str)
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
        let spans = if let Some(entry) = self.languages.get(canonical) {
            self.highlight_tree_sitter(entry, code)
        } else if let Some(entry) = self.custom.get(canonical) {
            entry.highlighter.highlight(code)
        } else {
            Vec::new()
        };
        cache.insert(key, spans.clone());
        spans
    }

    fn highlight_tree_sitter(&self, entry: &TreeSitterEntry, code: &str) -> Vec<HighlightSpan> {
        let mut injections: HashMap<&str, &HighlightConfiguration> = HashMap::new();
        for (id, language) in &self.languages {
            injections.insert(id.as_str(), language.config.as_ref());
        }
        for (alias, id) in &self.aliases {
            if let Some(language) = self.languages.get(id) {
                injections.insert(alias.as_str(), language.config.as_ref());
            }
        }
        HIGHLIGHTER.with(|cell| {
            let mut highlighter = cell.borrow_mut();
            let mut raw: Vec<HighlightSpan> = Vec::new();
            let mut stack: Vec<(usize, HighlightKind)> = Vec::new();
            let mut consumed = 0usize;
            let events = match highlighter.highlight(&entry.config, code.as_bytes(), None, |name| {
                injections.get(name).copied()
            }) {
                Ok(events) => events,
                Err(_) => return Vec::new(),
            };
            for event in events {
                match event {
                    Ok(HighlightEvent::Source { end, .. }) => consumed = end,
                    Ok(HighlightEvent::HighlightStart(highlight)) => {
                        if let Some(kind) = highlight_kind(highlight.0) {
                            stack.push((consumed, kind));
                        }
                    }
                    Ok(HighlightEvent::HighlightEnd) => {
                        if let Some((start, kind)) = stack.pop() {
                            if start < consumed && consumed <= code.len() {
                                raw.push(HighlightSpan {
                                    start: u32::try_from(start).unwrap_or(u32::MAX),
                                    end: u32::try_from(consumed).unwrap_or(u32::MAX),
                                    kind,
                                });
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            normalize_spans(raw)
        })
    }

    fn ensure_free(&self, id: &str, aliases: &[&str]) -> Result<(), StreamMarkdownError> {
        if self.languages.contains_key(id) || self.custom.contains_key(id) {
            return Err(StreamMarkdownError::InvalidRegistration(format!(
                "language {id} is already registered"
            )));
        }
        for alias in aliases {
            if alias.trim().is_empty() {
                return Err(StreamMarkdownError::InvalidRegistration(
                    "alias must not be empty".to_string(),
                ));
            }
            let alias = alias.trim().to_ascii_lowercase();
            if self.languages.contains_key(&alias) || self.custom.contains_key(&alias) {
                return Err(StreamMarkdownError::InvalidRegistration(format!(
                    "alias {alias} collides with a registered language"
                )));
            }
            if let Some(existing) = self.aliases.get(&alias) {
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

/// Drop annotation-only captures such as nvim-treesitter's `@spell`.
///
/// `tree-sitter-highlight` keeps the *last* capture attached to a node, so a
/// trailing annotation capture (for example `(comment) @comment @spell`) would
/// silently discard the real highlight. Removing the annotation keeps comments
/// and strings coloured.
fn sanitize_highlights_query(query: &str) -> String {
    if !query.contains("@spell") {
        return query.to_string();
    }
    query.replace("@spell", "")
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

/// Turn tree-sitter's nested highlight ranges into a flat, ordered,
/// non-overlapping span list. The innermost capture wins on overlap; adjacent
/// spans with the same kind are merged.
fn normalize_spans(mut raw: Vec<HighlightSpan>) -> Vec<HighlightSpan> {
    if raw.is_empty() {
        return raw;
    }
    raw.sort_by_key(|span| (span.start, std::cmp::Reverse(span.end)));
    let mut spans = Vec::with_capacity(raw.len());
    let mut stack: Vec<HighlightSpan> = Vec::new();
    let mut position = raw[0].start;
    let mut index = 0usize;
    while index < raw.len() || !stack.is_empty() {
        let next_start = raw.get(index).map_or(u32::MAX, |span| span.start);
        let next_end = stack.last().map_or(u32::MAX, |span| span.end);
        let boundary = next_start.min(next_end);
        if boundary > position {
            if let Some(active) = stack.last() {
                push_merged(
                    &mut spans,
                    HighlightSpan {
                        start: position,
                        end: boundary,
                        kind: active.kind,
                    },
                );
            }
            position = boundary;
        }
        if next_start == position {
            while raw.get(index).is_some_and(|span| span.start == position) {
                stack.push(raw[index]);
                index += 1;
            }
        } else {
            while stack.last().is_some_and(|span| span.end <= position) {
                stack.pop();
            }
        }
    }
    spans
}

fn push_merged(spans: &mut Vec<HighlightSpan>, span: HighlightSpan) {
    if let Some(last) = spans.last_mut() {
        if last.kind == span.kind && last.end == span.start {
            last.end = span.end;
            return;
        }
    }
    spans.push(span);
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

    #[test]
    fn every_highlight_kind_has_a_capture_mapping() {
        use crate::ir::HighlightKind::*;
        let all = [
            Keyword,
            Type,
            Function,
            Method,
            Property,
            Variable,
            Parameter,
            String,
            Escape,
            Number,
            Constant,
            Comment,
            Operator,
            Punctuation,
            Attribute,
            Tag,
            DiffAdd,
            DiffDelete,
            DiffHunk,
        ];
        let mapped: std::collections::HashSet<super::HighlightKind> = super::RECOGNIZED_CAPTURES
            .iter()
            .map(|(_, kind)| *kind)
            .collect();
        for kind in all {
            assert!(mapped.contains(&kind), "{kind:?} has no capture mapping");
        }
    }

    #[test]
    fn spell_annotations_are_stripped_from_queries() {
        assert_eq!(
            super::sanitize_highlights_query("(comment) @comment @spell"),
            "(comment) @comment "
        );
        assert_eq!(
            super::sanitize_highlights_query("(string) @string"),
            "(string) @string"
        );
    }

    #[cfg(feature = "lang-json")]
    #[test]
    fn broken_tree_sitter_query_is_reported() {
        let mut registry = LanguageRegistry::new();
        let error = registry
            .register_tree_sitter(super::TreeSitterLanguageSpec {
                id: "broken",
                aliases: &[],
                language: tree_sitter_json::LANGUAGE.into(),
                highlights_query: "(this-is-not-a-node) @keyword",
                injections_query: "",
                locals_query: "",
            })
            .expect_err("invalid query");
        assert!(matches!(
            error,
            StreamMarkdownError::HighlightConfiguration { .. }
        ));
    }
}
