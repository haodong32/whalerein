//! StreamMarkdown kernel: CommonMark/GFM parsing into a flat arena IR plus a
//! pluggable syntax-highlighting dispatcher.
//!
//! The crate has no UI, no IO, no business logic and no network dependency. It
//! produces semantics only; colours, fonts, spacing, localisation, clipboard
//! and navigation stay in the platform components.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod cache;
mod ir;
mod options;
mod parser;
mod stable_id;

pub mod highlight;

pub use cache::HighlightCacheStats;
pub use highlight::{CustomHighlighter, DiffHighlighter, LanguageRegistry, TreeSitterLanguageSpec};
pub use ir::{
    AlertKind, HighlightKind, HighlightSpan, InlineKind, InlineLink, InlineSpan, InlineStyle,
    MarkdownBlock, MarkdownBlockKind, MarkdownDocument, MarkdownListItem, TableAlignment,
};
pub use options::ParseOptions;

use std::sync::Mutex;

use cache::HighlightCache;

/// Errors surfaced by registry construction. Parsing itself never fails: an
/// unsupported construct degrades to text instead of aborting the render.
#[derive(Debug, thiserror::Error)]
pub enum StreamMarkdownError {
    /// A language id or alias was empty or already registered by another entry.
    #[error("invalid language registration: {0}")]
    InvalidRegistration(String),
    /// A tree-sitter highlight configuration could not be compiled.
    #[error("invalid highlight configuration for {language}: {reason}")]
    HighlightConfiguration {
        /// Language id whose configuration failed.
        language: String,
        /// Underlying query/compile error.
        reason: String,
    },
}

/// The parse and highlight entry point.
///
/// The engine owns a small bounded highlight cache behind a mutex, so a single
/// instance can be shared from any thread. Wrap it in an `Arc`/`OnceLock` and
/// call it from arbitrary threads.
pub struct StreamMarkdownEngine {
    registry: LanguageRegistry,
    cache: Mutex<HighlightCache>,
}

impl StreamMarkdownEngine {
    /// Build an engine over a fixed registry.
    pub fn new(registry: LanguageRegistry) -> Self {
        Self {
            registry,
            cache: Mutex::new(HighlightCache::default()),
        }
    }

    /// Borrow the registry this engine was built with.
    pub fn registry(&self) -> &LanguageRegistry {
        &self.registry
    }

    /// Parse Markdown into the arena IR. Never fails.
    pub fn parse_markdown(&self, text: &str, options: &ParseOptions) -> MarkdownDocument {
        let mut cache = self.lock_cache();
        parser::parse_markdown(text, options, &self.registry, &mut cache)
    }

    /// Highlight one code block. Unknown or filtered languages yield no spans.
    ///
    /// Blocks larger than [`ParseOptions::max_highlight_bytes`] (32 KB by default) are
    /// skipped: colouring 32 KB of code costs more than the frame budget the
    /// host is trying to protect.
    pub fn highlight_code(&self, code: &str, language: Option<&str>) -> Vec<HighlightSpan> {
        if code.len() > usize::try_from(options::DEFAULT_MAX_HIGHLIGHT_BYTES).unwrap_or(usize::MAX)
        {
            return Vec::new();
        }
        let mut cache = self.lock_cache();
        highlight::highlight_code_with(&self.registry, code, language, &mut cache)
    }

    /// Snapshot of the highlight cache hit/miss counters.
    #[must_use]
    pub fn cache_stats(&self) -> HighlightCacheStats {
        self.lock_cache().stats()
    }

    /// Reset the highlight cache counters without dropping cached entries.
    pub fn reset_cache_stats(&self) {
        self.lock_cache().reset_stats();
    }

    /// Number of entries the bounded highlight cache may hold.
    #[must_use]
    pub fn cache_capacity(&self) -> usize {
        self.lock_cache().capacity()
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, HighlightCache> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

// The FFI layer stores the engine in a process-wide `OnceLock`, so it must be
// shareable across threads. This assertion is checked at compile time.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<StreamMarkdownEngine>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_exposes_registry_and_cache_controls() {
        let engine = StreamMarkdownEngine::new(LanguageRegistry::new());
        assert_eq!(engine.cache_capacity(), cache::DEFAULT_CAPACITY);
        assert_eq!(engine.cache_stats(), HighlightCacheStats::default());
        let _ = engine.parse_markdown("# hello", &ParseOptions::default());
        engine.reset_cache_stats();
        assert_eq!(engine.cache_stats(), HighlightCacheStats::default());
        assert!(engine.registry().languages().next().is_none());
        assert!(engine.highlight_code("x", None).is_empty());
    }
}
