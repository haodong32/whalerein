//! Session selector decisions shared by every session command.
//!
//! The CLI resolves one `<SESSION_ID>` positional exactly once, before
//! dispatch. This module owns the pure parts of that resolution: the explicit
//! `-` placeholder for `WHALEREIN_SESSION`, the exact-local fast path, and the
//! matching rules for one bounded page of recent Host sessions. Cache and Host
//! access stay in `run`.
//!
//! Session ids are opaque Host values; the client never invents a format for
//! them. An id that exactly matches the local inventory is already
//! authoritative and resolves with zero extra requests. Every other non-empty
//! argument costs exactly one bounded recent page: an exact page match or a
//! unique prefix expands to the full id, while a page miss forwards the literal
//! argument so a full id the cache and page do not know still reaches the Host.
//! A command whose own deadline leaves less than one second skips that page so
//! a short observation window is never spent on resolution.

use std::time::Duration;

use crate::output::sanitize_field;

/// Environment variable read when the positional is the `-` placeholder.
pub(crate) const SESSION_ENV: &str = "WHALEREIN_SESSION";

/// Explicit placeholder that reads the session id from [`SESSION_ENV`].
pub(crate) const SESSION_ENV_PLACEHOLDER: &str = "-";

/// Recent-session page size requested for one session-argument lookup.
///
/// Resolution reads exactly one page and never paginates.
pub(crate) const PREFIX_PAGE_LIMIT: u32 = 100;

/// Candidates named by an ambiguous-prefix failure.
pub(crate) const MAX_PREFIX_CANDIDATES: usize = 5;

/// Smallest remaining command budget that justifies one inventory page read.
///
/// A command with a shorter observation window keeps that whole window for
/// itself: the literal argument is forwarded instead, which is exactly the
/// behavior a session command had before prefix lookup existed. Without this
/// guard a very short `--timeout` could be spent entirely on the page.
pub(crate) const PAGE_MIN_BUDGET: Duration = Duration::from_secs(1);

/// Session id columns kept in an ambiguity message.
const SHORT_SESSION_ID_CHARS: usize = 12;

/// Title columns kept in an ambiguity message.
const CANDIDATE_TITLE_CHARS: usize = 60;

/// Why one session positional could not become an input value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionInputError {
    /// `-` was passed but `WHALEREIN_SESSION` is missing or blank.
    MissingEnvironment,
}

impl SessionInputError {
    /// Local `invalid_argument` message. It names the variable to export.
    pub(crate) fn message(self) -> String {
        match self {
            Self::MissingEnvironment => format!(
                "session id \"{SESSION_ENV_PLACEHOLDER}\" reads {SESSION_ENV}, which is not set or blank; export {SESSION_ENV}=<session-id> or pass the full session id"
            ),
        }
    }
}

/// One session named by an ambiguous prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub(crate) session_id: String,
    pub(crate) title: String,
}

/// Outcome of matching one bounded inventory page against a short prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PageMatch {
    /// The page contains one exact or uniquely prefixed session.
    Resolved(String),
    /// Several recent sessions share the prefix.
    Ambiguous(Vec<Candidate>),
    /// No recent session matches the prefix.
    Empty,
}

/// Resolve the positional into the value used for lookup.
///
/// Any value other than `-` is used verbatim and always wins over the
/// environment. `-` reads `WHALEREIN_SESSION`, trimmed; a missing or blank
/// variable is a local argument error rather than an empty session lookup.
pub(crate) fn resolve_input(
    argument: &str,
    environment: Option<&str>,
) -> Result<String, SessionInputError> {
    if argument != SESSION_ENV_PLACEHOLDER {
        return Ok(argument.to_owned());
    }
    match environment.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => Ok(value.to_owned()),
        None => Err(SessionInputError::MissingEnvironment),
    }
}

/// Whether a command has enough budget left to spend on one inventory page.
///
/// `None` is an unbounded command and always reads the page.
pub(crate) fn should_read_inventory_page(remaining: Option<Duration>) -> bool {
    remaining.is_none_or(|remaining| remaining > PAGE_MIN_BUDGET)
}

/// Whether `value` has the canonical 36-byte hyphenated UUID shape
/// (`8-4-4-4-12` ASCII hex).
///
/// Host-minted public session ids use canonical UUIDs, so a cold-cache
/// invocation carrying a complete UUID can skip the extra recent-page lookup
/// without assuming a magic length cutoff; truncated UUID prefixes and
/// non-UUID opaque ids still resolve through the single bounded page.
pub(crate) fn is_canonical_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, byte)| match index {
        8 | 13 | 18 | 23 => *byte == b'-',
        _ => byte.is_ascii_hexdigit(),
    })
}

/// Decide whether one resolved argument needs the one bounded inventory page.
///
/// An exact local id or a canonical full UUID is already complete, so both stay
/// on the zero-extra-request fast path. An empty argument is rejected by the
/// key constructor and must not trigger a Host read either. Every other
/// non-empty argument reads exactly one page, which makes short prefixes work
/// on a cold local inventory too.
pub(crate) fn needs_inventory_page(argument: &str, known_session_ids: &[String]) -> bool {
    !argument.is_empty()
        && !is_canonical_uuid(argument)
        && !known_session_ids.iter().any(|id| id == argument)
}

/// Match one bounded page against one session argument.
///
/// An exact id on the page wins before prefix counting, so a full id is always
/// accepted even when another session id extends it. Prefix comparison is
/// case-insensitive.
pub(crate) fn match_page<'a>(
    argument: &str,
    rows: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> PageMatch {
    let needle = argument.to_lowercase();
    let mut candidates = Vec::new();
    for (session_id, title) in rows {
        if session_id == argument {
            return PageMatch::Resolved(session_id.to_owned());
        }
        if is_strict_prefix(session_id, &needle) {
            candidates.push(Candidate {
                session_id: session_id.to_owned(),
                title: title.to_owned(),
            });
        }
    }
    match candidates.len() {
        0 => PageMatch::Empty,
        1 => PageMatch::Resolved(candidates.remove(0).session_id),
        _ => PageMatch::Ambiguous(candidates),
    }
}

/// `invalid_argument` message for an ambiguous prefix.
///
/// Candidate ids and titles are Host data, so every field is sanitized (no
/// control characters) and bounded. At most [`MAX_PREFIX_CANDIDATES`] rows are
/// named.
pub(crate) fn ambiguous_message(argument: &str, candidates: &[Candidate]) -> String {
    let shown: Vec<String> = candidates
        .iter()
        .take(MAX_PREFIX_CANDIDATES)
        .map(|candidate| {
            let id = bounded(&candidate.session_id, SHORT_SESSION_ID_CHARS);
            let title = bounded(&candidate.title, CANDIDATE_TITLE_CHARS);
            if title.is_empty() {
                id
            } else {
                format!("{id} ({title})")
            }
        })
        .collect();
    format!(
        "session prefix \"{}\" matches {} recent session{}: {}; pass the full session ID to select one",
        bounded(argument, SHORT_SESSION_ID_CHARS),
        candidates.len(),
        if candidates.len() == 1 { "" } else { "s" },
        shown.join(", "),
    )
}

/// Whether `session_id` starts with the lowercased `needle` and extends it.
///
/// Both sides are compared after the same Unicode lowercasing so a non-ASCII
/// id can never make a byte-offset slice land inside one character. An equal
/// value is not a prefix; the exact-match branch handles it.
fn is_strict_prefix(session_id: &str, needle: &str) -> bool {
    let lowered = session_id.to_lowercase();
    lowered.len() > needle.len() && lowered.starts_with(needle)
}

/// Sanitize Host/user data and cap it at `max_chars` characters.
fn bounded(value: &str, max_chars: usize) -> String {
    let sanitized = sanitize_field(value);
    let mut bounded: String = sanitized.chars().take(max_chars).collect();
    if sanitized.chars().count() > max_chars {
        bounded.push('…');
    }
    bounded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_placeholder_reads_the_environment_only_for_a_dash() {
        assert_eq!(
            resolve_input("-", Some(" session-1\n")).unwrap(),
            "session-1"
        );
        assert_eq!(
            resolve_input("explicit", Some("from-env")).unwrap(),
            "explicit"
        );
        assert_eq!(resolve_input("explicit", None).unwrap(), "explicit");
        assert_eq!(resolve_input("", None).unwrap(), "");
        for environment in [None, Some(""), Some("   \n\t")] {
            let error = resolve_input("-", environment).unwrap_err();
            assert_eq!(error, SessionInputError::MissingEnvironment);
            let message = error.message();
            assert!(message.contains("WHALEREIN_SESSION"), "{message}");
            assert!(message.contains("not set or blank"), "{message}");
        }
    }

    #[test]
    fn only_an_exact_local_id_or_full_uuid_skips_the_inventory_page() {
        let known = vec!["session-1".to_owned(), "SESSION-Alpha".to_owned()];
        assert!(!needs_inventory_page("session-1", &known));
        assert!(!needs_inventory_page("SESSION-Alpha", &known));
        // A canonical 36-char UUID skips the page even on a cold cache.
        let uuid = "0195a2c4-7f3b-7000-8000-123456789abc";
        assert!(is_canonical_uuid(uuid));
        assert!(is_canonical_uuid("0195A2C4-7F3B-7000-8000-123456789ABC"));
        assert!(!needs_inventory_page(uuid, &[]));
        // Truncated UUID prefixes and malformed 36-char strings still resolve via page.
        assert!(!is_canonical_uuid(&uuid[..35]));
        assert!(!is_canonical_uuid("0195a2c4-7f3b-7000-8000-123456789abg"));
        assert!(!is_canonical_uuid("0195a2c4_7f3b-7000-8000-123456789abc"));
        assert!(needs_inventory_page(&uuid[..8], &[]));
        assert!(needs_inventory_page(&uuid[..35], &[]));
        // Unknown and short values read one page, warm or cold.
        assert!(needs_inventory_page("session-2", &known));
        assert!(needs_inventory_page("session-al", &known));
        assert!(needs_inventory_page("session-1", &[]));
        // An empty value is rejected by the key constructor, never by a read.
        assert!(!needs_inventory_page("", &known));
        assert!(!needs_inventory_page("", &[]));
    }

    #[test]
    fn a_tight_command_budget_skips_the_inventory_page() {
        assert!(should_read_inventory_page(None));
        assert!(should_read_inventory_page(Some(Duration::from_secs(120))));
        assert!(should_read_inventory_page(Some(Duration::from_millis(
            1_001
        ))));
        assert!(!should_read_inventory_page(Some(PAGE_MIN_BUDGET)));
        assert!(!should_read_inventory_page(Some(Duration::from_millis(
            300
        ))));
        assert!(!should_read_inventory_page(Some(Duration::ZERO)));
    }

    #[test]
    fn page_exact_match_wins_over_an_extending_session() {
        let page = [("s-1", "Short"), ("s-12", "Longer")];
        assert_eq!(match_page("s-1", page), PageMatch::Resolved("s-1".into()));
    }

    #[test]
    fn page_unique_and_ambiguous_prefixes_are_classified() {
        let page = [("s-001", "One"), ("s-002", "Two")];
        assert_eq!(
            match_page("s-0", page),
            PageMatch::Ambiguous(vec![
                Candidate {
                    session_id: "s-001".into(),
                    title: "One".into(),
                },
                Candidate {
                    session_id: "s-002".into(),
                    title: "Two".into(),
                },
            ])
        );
        assert_eq!(
            match_page("S-00", page),
            PageMatch::Ambiguous(vec![
                Candidate {
                    session_id: "s-001".into(),
                    title: "One".into(),
                },
                Candidate {
                    session_id: "s-002".into(),
                    title: "Two".into(),
                },
            ])
        );
        assert_eq!(
            match_page("s-002", page),
            PageMatch::Resolved("s-002".into())
        );
        assert_eq!(match_page("s-002-long", page), PageMatch::Empty);
        assert_eq!(match_page("absent", page), PageMatch::Empty);
    }

    #[test]
    fn ambiguous_message_names_at_most_five_sanitized_bounded_candidates() {
        let candidates: Vec<Candidate> = (0..7)
            .map(|index| Candidate {
                session_id: format!("session-{index}-0123456789"),
                title: if index == 0 {
                    "line\nbreak\u{1b}[31m red".to_owned()
                } else if index == 1 {
                    "x".repeat(200)
                } else {
                    format!("Title {index}")
                },
            })
            .collect();
        let message = ambiguous_message("session-", &candidates);
        assert!(message.contains("matches 7 recent sessions"), "{message}");
        assert_eq!(message.matches('(').count(), MAX_PREFIX_CANDIDATES);
        for forbidden in ['\u{1b}', '\n', '\r', '\t'] {
            assert!(!message.contains(forbidden), "{message:?}");
        }
        assert!(message.contains('…'), "{message}");
        assert!(message.len() < 700, "{message}");
        assert!(message.contains("pass the full session ID"), "{message}");
    }

    #[test]
    fn ambiguous_message_without_titles_keeps_the_candidate_id() {
        let candidates = vec![Candidate {
            session_id: "s-001".into(),
            title: String::new(),
        }];
        let message = ambiguous_message("s-", &candidates);
        assert!(message.contains("s-001;"), "{message}");
        assert!(!message.contains("()"), "{message}");
    }

    #[test]
    fn bounded_fields_never_keep_control_characters() {
        let sanitized = bounded("\u{7}bell\u{1b}]8;;x\u{7}", 40);
        assert!(!sanitized.contains('\u{7}'), "{sanitized:?}");
        assert!(!sanitized.contains('\u{1b}'), "{sanitized:?}");
        assert_eq!(bounded("abcdef", 3), "abc…");
        assert_eq!(bounded("abc", 3), "abc");
        assert_eq!(bounded("", 3), "");
    }
}
