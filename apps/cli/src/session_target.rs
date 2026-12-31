//! Session selector decisions shared by every session command.
//!
//! The CLI resolves one `<SESSION_ID>` positional exactly once, before
//! dispatch. This module owns the pure parts of that resolution: the explicit
//! `-` placeholder for `WHALEREIN_SESSION`, the `@latest` placeholder for the
//! most recent session, the exact-local fast path, and the matching rules for
//! one bounded page of recent Host sessions. It also owns the pure `session
//! list --cwd` filter. Cache and Host access stay in `run`.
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

use whalerein_core::api::{SessionList, SessionSummary};

use crate::output::sanitize_field;

/// Environment variable read when the positional is the `-` placeholder.
pub(crate) const SESSION_ENV: &str = "WHALEREIN_SESSION";

/// Explicit placeholder that reads the session id from [`SESSION_ENV`].
pub(crate) const SESSION_ENV_PLACEHOLDER: &str = "-";

/// Explicit placeholder that resolves to the most recent Host session.
///
/// It is a local selector only: it is never forwarded to the Host as a session
/// id, and an empty or unreadable recent page is a local `not_found`.
pub(crate) const SESSION_LATEST_PLACEHOLDER: &str = "@latest";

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

/// Whether `value` is one complete Host public session id.
///
/// Hub mints `PublicSessionId` values as 32 lowercase hex characters; other
/// generations (and the pairing-era fixtures) used a canonical 36-byte
/// hyphenated UUID (`8-4-4-4-12`). Both are complete ids, so a cold-cache
/// invocation can skip the extra recent-page lookup. Truncated ids and other
/// opaque values remain prefixes and resolve through the single bounded page.
pub(crate) fn is_complete_session_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() == 32 {
        return bytes.iter().all(u8::is_ascii_hexdigit);
    }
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
        && !is_complete_session_id(argument)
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

/// Normalize one working directory for the `session list --cwd` exact match.
///
/// The Host reports absolute working directories and may run on a platform
/// other than the CLI. A trailing `/` or `\` names the same directory, so both
/// the filter and every row are normalized the same way before comparison.
/// Roots are preserved (`/` stays `/`; `C:\` and `C:/` both normalize to `C:`),
/// while whitespace is part of the path: only a wholly blank filter means
/// "unfiltered", and a blank row path never matches a root.
fn normalize_cwd(value: &str) -> &str {
    let stripped = value.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        if value.is_empty() {
            ""
        } else if value.starts_with('/') {
            "/"
        } else {
            "\\"
        }
    } else {
        stripped
    }
}

/// Filter one aggregated session inventory to a single working directory.
///
/// `session list` applies this before its display cap, so `--limit` counts
/// matching sessions rather than truncating first. An absent or blank value
/// keeps every row, matching the Host's unfiltered listing.
pub(crate) fn filter_sessions_by_cwd(list: &mut SessionList, cwd: Option<&str>) {
    let Some(cwd) = cwd.filter(|cwd| !cwd.trim().is_empty()) else {
        return;
    };
    let wanted = normalize_cwd(cwd);
    list.sessions
        .retain(|session| normalize_cwd(&session.cwd) == wanted);
}

/// Choose the session `@latest` resolves to from one bounded recent page.
///
/// Non-archived sessions are preferred over archived ones, which keeps the
/// placeholder aligned with the default `session list` visibility even when a
/// peer answers an archived-hidden request with archived rows. Within the
/// preferred set the most recently updated session wins; equal timestamps fall
/// back to the smallest session id, so the choice is deterministic.
pub(crate) fn select_latest_from_page(sessions: &[SessionSummary]) -> Option<&str> {
    let newest = |archived: bool| {
        sessions
            .iter()
            .filter(move |session| session.archived == archived)
            .min_by(|left, right| {
                right
                    .updated_at_unix_ms
                    .cmp(&left.updated_at_unix_ms)
                    .then_with(|| left.session_id.cmp(&right.session_id))
            })
    };
    newest(false)
        .or_else(|| newest(true))
        .map(|session| session.session_id.as_str())
}

/// Local `not_found` message for an `@latest` placeholder that cannot resolve.
///
/// The page is either empty or unreadable; the message names the placeholder
/// and the Host, and points at the listing command that makes the selection
/// explicit. It never claims the literal value reached the Host.
pub(crate) fn latest_unresolved_message(host_id: &str) -> String {
    let host = sanitize_field(host_id);
    format!(
        "session id \"{SESSION_LATEST_PLACEHOLDER}\" has no recent session to resolve on host \"{host}\"; run `whalerein session list --host {host}` and pass the session id you want"
    )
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
        assert!(is_complete_session_id(uuid));
        assert!(is_complete_session_id(
            "0195A2C4-7F3B-7000-8000-123456789ABC"
        ));
        assert!(!needs_inventory_page(uuid, &[]));
        // Truncated UUID prefixes and malformed 36-char strings still resolve via page.
        assert!(!is_complete_session_id(&uuid[..35]));
        assert!(!is_complete_session_id(
            "0195a2c4-7f3b-7000-8000-123456789abg"
        ));
        assert!(!is_complete_session_id(
            "0195a2c4_7f3b-7000-8000-123456789abc"
        ));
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

    fn summary(session_id: &str, updated_at_unix_ms: i64, archived: bool) -> SessionSummary {
        SessionSummary {
            session_id: session_id.into(),
            title: String::new(),
            cwd: "/work".into(),
            created_at_unix_ms: 0,
            updated_at_unix_ms,
            running: false,
            agent_available: true,
            blank: false,
            parent_session_id: String::new(),
            origin: String::new(),
            history_cursor: String::new(),
            source_capabilities: None,
            queued_prompts: 0,
            archived,
            instance_id: String::new(),
            needs_confirmation: false,
        }
    }

    fn list(sessions: Vec<SessionSummary>) -> SessionList {
        SessionList {
            sessions,
            source: "remote".into(),
            complete: true,
            next_cursor: None,
            archived_count: 0,
            workspaces: Vec::new(),
        }
    }

    #[test]
    fn latest_prefers_the_newest_non_archived_session() {
        let sessions = [
            summary("archived-newest", 300, true),
            summary("session-new", 200, false),
            summary("session-old", 100, false),
        ];
        assert_eq!(
            select_latest_from_page(&sessions),
            Some("session-new"),
            "the newest archived session must not win over a visible one"
        );
    }

    #[test]
    fn latest_breaks_ties_by_session_id_and_falls_back_to_archived() {
        let tied = [
            summary("session-b", 200, false),
            summary("session-a", 200, false),
        ];
        assert_eq!(select_latest_from_page(&tied), Some("session-a"));

        // Archived rows still resolve when the page has no visible session.
        let archived_only = [
            summary("archived-old", 100, true),
            summary("archived-new", 200, true),
        ];
        assert_eq!(
            select_latest_from_page(&archived_only),
            Some("archived-new")
        );
        assert_eq!(select_latest_from_page(&[]), None);
    }

    #[test]
    fn cwd_filter_trims_trailing_slashes_and_keeps_the_root() {
        let mut sessions = list(vec![
            SessionSummary {
                session_id: "one".into(),
                cwd: "/work/project".into(),
                ..summary("one", 3, false)
            },
            SessionSummary {
                session_id: "two".into(),
                cwd: "/work/project/".into(),
                ..summary("two", 2, false)
            },
            SessionSummary {
                session_id: "nested".into(),
                cwd: "/work/project/sub".into(),
                ..summary("nested", 1, false)
            },
        ]);
        filter_sessions_by_cwd(&mut sessions, Some("/work/project/"));
        assert_eq!(
            sessions
                .sessions
                .iter()
                .map(|session| session.session_id.as_str())
                .collect::<Vec<_>>(),
            ["one", "two"]
        );

        let mut root = list(vec![
            SessionSummary {
                session_id: "root".into(),
                cwd: "/".into(),
                ..summary("root", 1, false)
            },
            SessionSummary {
                session_id: "deep".into(),
                cwd: "/work".into(),
                ..summary("deep", 2, false)
            },
        ]);
        filter_sessions_by_cwd(&mut root, Some("/"));
        assert_eq!(root.sessions.len(), 1);
        assert_eq!(root.sessions[0].session_id, "root");

        // An absent or blank filter keeps the whole inventory.
        let mut unfiltered = list(vec![summary("any", 1, false)]);
        filter_sessions_by_cwd(&mut unfiltered, None);
        filter_sessions_by_cwd(&mut unfiltered, Some("   "));
        assert_eq!(unfiltered.sessions.len(), 1);
    }

    #[test]
    fn cwd_filter_handles_windows_separators_roots_and_significant_whitespace() {
        let mut windows = list(vec![
            SessionSummary {
                session_id: "win-plain".into(),
                cwd: r"C:\Users\me\project".into(),
                ..summary("win-plain", 4, false)
            },
            SessionSummary {
                session_id: "win-slash".into(),
                cwd: r"C:\Users\me\project\".into(),
                ..summary("win-slash", 3, false)
            },
            SessionSummary {
                session_id: "win-nested".into(),
                cwd: r"C:\Users\me\project\sub".into(),
                ..summary("win-nested", 2, false)
            },
            SessionSummary {
                session_id: "drive-root".into(),
                cwd: r"C:\".into(),
                ..summary("drive-root", 1, false)
            },
        ]);
        filter_sessions_by_cwd(&mut windows, Some(r"C:\Users\me\project\"));
        assert_eq!(
            windows
                .sessions
                .iter()
                .map(|session| session.session_id.as_str())
                .collect::<Vec<_>>(),
            ["win-plain", "win-slash"]
        );

        let mut drive_root = list(vec![
            SessionSummary {
                session_id: "drive".into(),
                cwd: r"C:\".into(),
                ..summary("drive", 2, false)
            },
            SessionSummary {
                session_id: "drive-work".into(),
                cwd: r"C:\work".into(),
                ..summary("drive-work", 1, false)
            },
        ]);
        filter_sessions_by_cwd(&mut drive_root, Some("C:/"));
        assert_eq!(
            drive_root
                .sessions
                .iter()
                .map(|session| session.session_id.as_str())
                .collect::<Vec<_>>(),
            ["drive"]
        );

        let whitespace = || {
            list(vec![
                SessionSummary {
                    session_id: "plain".into(),
                    cwd: "/work/a".into(),
                    ..summary("plain", 3, false)
                },
                SessionSummary {
                    session_id: "trailing-space".into(),
                    cwd: "/work/a ".into(),
                    ..summary("trailing-space", 2, false)
                },
                SessionSummary {
                    session_id: "leading-space".into(),
                    cwd: " /work/a".into(),
                    ..summary("leading-space", 1, false)
                },
            ])
        };
        let mut trailing = whitespace();
        filter_sessions_by_cwd(&mut trailing, Some("/work/a "));
        assert_eq!(
            trailing
                .sessions
                .iter()
                .map(|session| session.session_id.as_str())
                .collect::<Vec<_>>(),
            ["trailing-space"]
        );
        let mut leading = whitespace();
        filter_sessions_by_cwd(&mut leading, Some(" /work/a"));
        assert_eq!(
            leading
                .sessions
                .iter()
                .map(|session| session.session_id.as_str())
                .collect::<Vec<_>>(),
            ["leading-space"]
        );
    }

    #[test]
    fn latest_unresolved_message_names_the_placeholder_and_sanitizes_the_host() {
        let message = latest_unresolved_message("host\u{1b}[31m");
        assert!(message.contains(SESSION_LATEST_PLACEHOLDER), "{message}");
        assert!(message.contains("no recent session"), "{message}");
        assert!(message.contains("whalerein session list"), "{message}");
        assert!(!message.contains('\u{1b}'), "{message:?}");
    }
}

#[cfg(test)]
mod complete_session_id_tests {
    use super::*;

    #[test]
    fn hub_public_session_ids_skip_the_inventory_page() {
        // Hub mints 32 lowercase hex public session ids (PublicSessionId), not
        // hyphenated UUIDs; a complete id must still take the zero-request path.
        let id = "ab".repeat(16);
        assert!(is_complete_session_id(&id));
        assert!(!needs_inventory_page(&id, &[]));
        assert!(!needs_inventory_page(&id.to_uppercase(), &[]));
        // A truncated id is a prefix, never a complete id.
        assert!(needs_inventory_page(&id[..31], &[]));
    }
}
