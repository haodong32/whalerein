//! Parse-time options. Every limit is enforced by the kernel so hosts never need
//! their own guards.

/// Default cap for highlighted code, used both by [`ParseOptions::default`] and
/// by [`crate::StreamMarkdownEngine::highlight_code`].
pub(crate) const DEFAULT_MAX_HIGHLIGHT_BYTES: u32 = 32_768;

/// Knobs for [`crate::StreamMarkdownEngine::parse_markdown`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseOptions {
    /// Mark the trailing open code fence or formula as not yet closed.
    pub streaming: bool,
    /// Enable `$...$`, `$$...$$`, `\(...\)` and `\[...\]` math.
    pub enable_math: bool,
    /// Enable pipe tables.
    pub enable_tables: bool,
    /// Enable `- [ ]`/`- [x]` task items.
    pub enable_tasklists: bool,
    /// Enable GitHub alerts.
    pub enable_alerts: bool,
    /// Enable `<details><summary>` folding blocks.
    pub enable_details: bool,
    /// Enable syntax highlighting for code blocks.
    pub enable_highlight: bool,
    /// Runtime language allow-list; `None` allows every registered language.
    pub enabled_languages: Option<Vec<String>>,
    /// Link schemes the host may open.
    pub allowed_link_schemes: Vec<String>,
    /// Nesting limit; deeper containers are flattened into plain blocks.
    pub max_nesting_depth: u8,
    /// Code blocks larger than this many bytes skip highlighting.
    pub max_highlight_bytes: u32,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self {
            streaming: false,
            enable_math: true,
            enable_tables: true,
            enable_tasklists: true,
            enable_alerts: true,
            enable_details: true,
            enable_highlight: true,
            enabled_languages: None,
            allowed_link_schemes: vec![
                "http".to_string(),
                "https".to_string(),
                "mailto".to_string(),
            ],
            max_nesting_depth: 16,
            max_highlight_bytes: DEFAULT_MAX_HIGHLIGHT_BYTES,
        }
    }
}
