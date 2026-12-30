//! Pure `/` and `@` completion trigger parser and commit policy.
//!
//! Keeping the grammar and the token replacement here makes the behaviour
//! unit-testable without a controller, a Host or a UI. The conversation store
//! only applies the resulting draft/selection transition.
//!
//! Grammar:
//! - `/` triggers only when the submitted text starts with `/` and no
//!   whitespace appears before the cursor, so a `/Users/...` path or URL never
//!   opens the command popup mid-composition.
//! - `@` triggers when it is preceded by the start of the text or whitespace
//!   and is followed by a run with no whitespace up to the cursor.

use crate::app_state::snapshot::{
    AppCompletionItem, AppCompletionItemKind, AppCompletionStatus, AppCompletionTrigger,
    AppDraftInlineToken, AppDraftRemoteRef, ComposerCompletionSnapshot,
    SessionConnectionPresentation,
};

/// One detected trigger token inside the draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DetectedTrigger {
    pub kind: AppCompletionTrigger,
    pub query: String,
    /// UTF-16 offset of the trigger character.
    pub start_utf16: u32,
    /// UTF-16 offset of the caret.
    pub end_utf16: u32,
}

/// What committing one item does to the composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CompletionCommit {
    /// Replace the draft and select an active skill.
    Skill { draft: String, skill: String },
    /// Keep `/trigger ` ready for command arguments.
    CommandArgs { draft: String, trigger: String },
    /// Replace `@query` and append one deduplicated remote reference.
    RemoteRef {
        draft: String,
        remote_ref: AppDraftRemoteRef,
    },
    /// Clear the token and dispatch the zero-argument command immediately.
    Instant { draft: String, trigger: String },
}

/// Convert one UTF-16 offset into a byte index. `None` when the offset falls
/// inside a surrogate pair or beyond the text.
pub(crate) fn utf16_to_byte(text: &str, offset_utf16: u32) -> Option<usize> {
    let mut units = 0u32;
    for (byte, character) in text.char_indices() {
        if units == offset_utf16 {
            return Some(byte);
        }
        units += character.len_utf16() as u32;
        if units > offset_utf16 {
            return None;
        }
    }
    (units == offset_utf16).then_some(text.len())
}

/// Replace one UTF-16 range with `replacement`.
pub(crate) fn replace_utf16(
    text: &str,
    start_utf16: u32,
    end_utf16: u32,
    replacement: &str,
) -> Option<String> {
    if end_utf16 < start_utf16 {
        return None;
    }
    let start = utf16_to_byte(text, start_utf16)?;
    let end = utf16_to_byte(text, end_utf16)?;
    let mut result = String::with_capacity(text.len() + replacement.len());
    result.push_str(&text[..start]);
    result.push_str(replacement);
    result.push_str(&text[end..]);
    Some(result)
}

/// Detect the trigger that owns the caret, if any.
pub(crate) fn detect_trigger(text: &str, cursor_utf16: u32) -> Option<DetectedTrigger> {
    let cursor = utf16_to_byte(text, cursor_utf16)?;
    let prefix = &text[..cursor];

    // `/`: only at the very start, and never once the composer contains
    // whitespace before the caret (which means it is a path/URL or arguments).
    // A path separator inside the token (`/Users/me`) is a filesystem path, not
    // a command, so it never opens the command popup.
    if let Some(rest) = prefix.strip_prefix('/') {
        if !rest
            .chars()
            .any(|character| character.is_whitespace() || character == '/' || character == '\\')
        {
            return Some(DetectedTrigger {
                kind: AppCompletionTrigger::Slash,
                query: rest.to_owned(),
                start_utf16: 0,
                end_utf16: cursor_utf16,
            });
        }
    }

    // `@`: the last token opener whose run has no whitespace up to the caret.
    let mut trigger_start = None;
    for (index, character) in prefix.char_indices() {
        if character != '@' {
            continue;
        }
        let preceded_by_start_or_space = prefix[..index]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace);
        if preceded_by_start_or_space {
            trigger_start = Some(index);
        }
    }
    let start = trigger_start?;
    let query = &prefix[start + 1..];
    if query.chars().any(char::is_whitespace) {
        return None;
    }
    let start_utf16 = prefix[..start].chars().map(char::len_utf16).sum::<usize>() as u32;
    Some(DetectedTrigger {
        kind: AppCompletionTrigger::At,
        query: query.to_owned(),
        start_utf16,
        end_utf16: cursor_utf16,
    })
}

/// Whether the conversation page reports a confirmed offline Host/Agent.
///
/// `Syncing` is transient alignment over a healthy link and must never show the
/// offline copy.
pub(crate) fn is_confirmed_offline(presentation: &SessionConnectionPresentation) -> bool {
    matches!(
        presentation,
        SessionConnectionPresentation::HostOffline { .. }
            | SessionConnectionPresentation::AgentOffline { .. }
            | SessionConnectionPresentation::Terminal { .. }
    )
}

/// Resolve the completion status for one refresh.
pub(crate) fn completion_status(
    presentation: &SessionConnectionPresentation,
    loading: bool,
) -> AppCompletionStatus {
    if is_confirmed_offline(presentation) {
        AppCompletionStatus::HostOffline
    } else if loading {
        AppCompletionStatus::Loading
    } else {
        AppCompletionStatus::Ready
    }
}

/// Match recognized leading `/command` or `/skill` tokens in `draft` against
/// the owning Agent's catalog so shells highlight only real commands/skills and
/// never arbitrary paths like `/Users/foo`.
pub(crate) fn recognized_inline_tokens(
    draft: &str,
    catalog: &[AppCompletionItem],
) -> Vec<AppDraftInlineToken> {
    let Some(rest) = draft.strip_prefix('/') else {
        return Vec::new();
    };
    let end_in_rest = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..end_in_rest];
    if name.is_empty() || name.contains('/') {
        return Vec::new();
    }
    let Some(matched) = catalog.iter().find(|item| {
        matches!(
            item.kind,
            AppCompletionItemKind::Command | AppCompletionItemKind::Skill
        ) && item
            .trigger_name
            .strip_prefix('/')
            .unwrap_or(&item.trigger_name)
            .eq_ignore_ascii_case(name)
    }) else {
        return Vec::new();
    };
    let token = &draft[..1 + end_in_rest];
    vec![AppDraftInlineToken {
        start_utf16: 0,
        end_utf16: token.chars().map(char::len_utf16).sum::<usize>() as u32,
        kind: matched.kind,
    }]
}

/// Filter `/` catalog items by the typed query.
///
/// Matching is a case-insensitive prefix of the trigger name with the leading
/// slash optional, which keeps `/rev` finding `/review`.
pub(crate) fn filter_slash_items(
    items: &[AppCompletionItem],
    query: &str,
) -> Vec<AppCompletionItem> {
    let query = query.to_ascii_lowercase();
    items
        .iter()
        .filter(|item| {
            let trigger = item
                .trigger_name
                .strip_prefix('/')
                .unwrap_or(&item.trigger_name)
                .to_ascii_lowercase();
            trigger.starts_with(&query)
        })
        .cloned()
        .collect()
}

/// Apply one completion item to the draft.
///
/// Returns `None` when the item does not belong to the snapshot's trigger.
pub(crate) fn commit_item(
    completion: &ComposerCompletionSnapshot,
    item: &AppCompletionItem,
    draft: &str,
) -> Option<CompletionCommit> {
    match completion.trigger {
        AppCompletionTrigger::Slash => {
            let trigger_name = normalize_trigger(&item.trigger_name);
            if trigger_name.is_empty() {
                return None;
            }
            let cleared = replace_utf16(
                draft,
                completion.replace_start_utf16,
                completion.replace_end_utf16,
                "",
            )?;
            match item.kind {
                AppCompletionItemKind::Skill => {
                    // Insert the skill trigger inline (matching PC agents and
                    // non-instant slash commands) so the draft tray stays
                    // strictly for file attachments and remote references.
                    let mut draft = cleared.trim_end().to_owned();
                    if !draft.is_empty() {
                        draft.push(' ');
                    }
                    draft.push_str(&trigger_name);
                    draft.push(' ');
                    Some(CompletionCommit::Skill {
                        draft,
                        skill: trigger_name,
                    })
                }
                AppCompletionItemKind::Command if item.instant => Some(CompletionCommit::Instant {
                    draft: cleared.trim_end().to_owned(),
                    trigger: trigger_name,
                }),
                AppCompletionItemKind::Command => {
                    // Keep the command ready for its arguments.
                    let mut draft = cleared.trim_end().to_owned();
                    if !draft.is_empty() {
                        draft.push(' ');
                    }
                    draft.push_str(&trigger_name);
                    draft.push(' ');
                    Some(CompletionCommit::CommandArgs {
                        draft,
                        trigger: trigger_name,
                    })
                }
                AppCompletionItemKind::RemoteFile | AppCompletionItemKind::RemoteDirectory => None,
            }
        }
        AppCompletionTrigger::At => {
            let path = item.path.as_deref()?;
            if !matches!(
                item.kind,
                AppCompletionItemKind::RemoteFile | AppCompletionItemKind::RemoteDirectory
            ) {
                return None;
            }
            let leaf = crate::app_state::snapshot::path_leaf(path);
            if leaf.is_empty() {
                return None;
            }
            let replacement = format!("{leaf} ");
            let draft = replace_utf16(
                draft,
                completion.replace_start_utf16,
                completion.replace_end_utf16,
                &replacement,
            )?;
            let kind = match item.kind {
                AppCompletionItemKind::RemoteDirectory => {
                    crate::app_state::snapshot::AppRemoteEntryKind::Directory
                }
                _ => {
                    if item.subtitle.starts_with("image") {
                        crate::app_state::snapshot::AppRemoteEntryKind::Image
                    } else {
                        crate::app_state::snapshot::AppRemoteEntryKind::File
                    }
                }
            };
            Some(CompletionCommit::RemoteRef {
                draft,
                remote_ref: AppDraftRemoteRef {
                    id: format!("remote-ref-{}", item.id),
                    host_name: String::new(),
                    display_path: item.subtitle.clone(),
                    full_path: path.to_owned(),
                    kind,
                },
            })
        }
    }
}

/// Normalize one server trigger token to the leading-slash form.
pub(crate) fn normalize_trigger(trigger_name: &str) -> String {
    let trimmed = trigger_name.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('/') {
        trimmed.to_owned()
    } else {
        format!("/{trimmed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_only_triggers_at_the_start_with_no_whitespace() {
        let trigger = detect_trigger("/rev", 4).expect("slash trigger");
        assert_eq!(trigger.kind, AppCompletionTrigger::Slash);
        assert_eq!(trigger.query, "rev");
        assert_eq!(trigger.start_utf16, 0);
        assert_eq!(trigger.end_utf16, 4);

        let empty = detect_trigger("/", 1).expect("empty query");
        assert_eq!(empty.query, "");

        assert!(
            detect_trigger("/Users/me", 9).is_none(),
            "a filesystem path beginning with a slash never opens the popup"
        );
        assert!(
            detect_trigger("please /rev", 11).is_none(),
            "a slash after text never triggers"
        );
        assert!(
            detect_trigger("/rev arg", 8).is_none(),
            "whitespace ends the trigger token"
        );
    }

    #[test]
    fn at_triggers_after_start_or_whitespace_and_rejects_paths_in_urls() {
        let trigger = detect_trigger("@read", 5).expect("at trigger");
        assert_eq!(trigger.kind, AppCompletionTrigger::At);
        assert_eq!(trigger.query, "read");
        assert_eq!(trigger.start_utf16, 0);
        assert_eq!(trigger.end_utf16, 5);

        let trigger = detect_trigger("look at @docs/", 14).expect("mid-sentence trigger");
        assert_eq!(trigger.query, "docs/");
        assert_eq!(trigger.start_utf16, 8);

        let empty = detect_trigger("hello @", 7).expect("empty query");
        assert_eq!(empty.query, "");

        assert!(
            detect_trigger("mailto:user@example.com", 23).is_none(),
            "an @ inside a word is an email, not a file trigger"
        );
        assert!(
            detect_trigger("@read some", 10).is_none(),
            "whitespace ends the @ token"
        );
        assert!(
            detect_trigger("no trigger", 10).is_none(),
            "plain text has no trigger"
        );
    }

    #[test]
    fn utf16_offsets_handle_non_bmp_text() {
        // One emoji is two UTF-16 code units.
        let text = "😀 @file";
        let trigger = detect_trigger(text, 8).expect("trigger after emoji");
        assert_eq!(trigger.start_utf16, 3);
        assert_eq!(trigger.query, "file");
        assert_eq!(
            replace_utf16(text, 3, 8, "leaf "),
            Some("😀 leaf ".to_owned())
        );
        assert_eq!(utf16_to_byte("😀", 1), None, "inside a surrogate pair");
        assert_eq!(utf16_to_byte("😀", 2), Some(4));
        assert_eq!(utf16_to_byte("😀", 3), None);
        assert_eq!(replace_utf16("abc", 2, 1, ""), None);
    }

    #[test]
    fn offline_status_never_flashes_during_syncing() {
        use crate::app_state::snapshot::SessionConnectionPresentation as Presentation;
        assert!(!is_confirmed_offline(&Presentation::Syncing));
        assert!(!is_confirmed_offline(&Presentation::Healthy {
            agent_count: None
        }));
        assert!(!is_confirmed_offline(&Presentation::Reconnecting));
        assert!(is_confirmed_offline(&Presentation::HostOffline {
            cached: false
        }));
        assert!(is_confirmed_offline(&Presentation::AgentOffline {
            name: None
        }));
        assert!(is_confirmed_offline(&Presentation::Terminal {
            code: "revoked".to_owned()
        }));
        assert_eq!(
            completion_status(&Presentation::Syncing, true),
            AppCompletionStatus::Loading
        );
        assert_eq!(
            completion_status(&Presentation::HostOffline { cached: false }, true),
            AppCompletionStatus::HostOffline
        );
        assert_eq!(
            completion_status(&Presentation::Healthy { agent_count: None }, false),
            AppCompletionStatus::Ready
        );
    }

    fn command_item(
        trigger: &str,
        kind: AppCompletionItemKind,
        instant: bool,
    ) -> AppCompletionItem {
        AppCompletionItem {
            id: trigger.to_owned(),
            title: trigger.to_owned(),
            subtitle: "desc".to_owned(),
            trigger_name: trigger.to_owned(),
            kind,
            instant,
            path: None,
        }
    }

    fn remote_item(path: &str, directory: bool) -> AppCompletionItem {
        AppCompletionItem {
            id: path.to_owned(),
            title: "leaf".to_owned(),
            subtitle: "relative/leaf".to_owned(),
            trigger_name: String::new(),
            kind: if directory {
                AppCompletionItemKind::RemoteDirectory
            } else {
                AppCompletionItemKind::RemoteFile
            },
            instant: false,
            path: Some(path.to_owned()),
        }
    }

    fn completion(
        trigger: AppCompletionTrigger,
        start: u32,
        end: u32,
    ) -> ComposerCompletionSnapshot {
        ComposerCompletionSnapshot {
            trigger,
            query: String::new(),
            replace_start_utf16: start,
            replace_end_utf16: end,
            status: AppCompletionStatus::Ready,
            items: Vec::new(),
            can_browse_host: true,
        }
    }

    #[test]
    fn slash_commit_policies_match_skills_commands_and_instants() {
        let slash = completion(AppCompletionTrigger::Slash, 0, 5);
        assert_eq!(
            commit_item(
                &slash,
                &command_item("/review", AppCompletionItemKind::Skill, false),
                "/revi"
            ),
            Some(CompletionCommit::Skill {
                draft: "/review ".to_owned(),
                skill: "/review".to_owned()
            })
        );
        assert_eq!(
            commit_item(
                &slash,
                &command_item("review", AppCompletionItemKind::Skill, false),
                "/revi"
            )
            .map(|commit| match commit {
                CompletionCommit::Skill { skill, .. } => skill,
                _ => String::new(),
            }),
            Some("/review".to_owned()),
            "a server trigger without a leading slash is normalized"
        );
        assert_eq!(
            commit_item(
                &slash,
                &command_item("/compact", AppCompletionItemKind::Command, true),
                "/comp"
            ),
            Some(CompletionCommit::Instant {
                draft: String::new(),
                trigger: "/compact".to_owned()
            })
        );
        assert_eq!(
            commit_item(
                &slash,
                &command_item("/review", AppCompletionItemKind::Command, false),
                "/revi"
            ),
            Some(CompletionCommit::CommandArgs {
                draft: "/review ".to_owned(),
                trigger: "/review".to_owned()
            })
        );
        assert_eq!(
            commit_item(&slash, &remote_item("/work/a", false), "/revi"),
            None,
            "a remote item never commits on the slash trigger"
        );
        assert_eq!(
            commit_item(
                &slash,
                &command_item("", AppCompletionItemKind::Command, false),
                "/"
            ),
            None
        );
    }

    #[test]
    fn at_commit_replaces_the_token_with_the_leaf_and_appends_a_ref() {
        let at = completion(AppCompletionTrigger::At, 4, 11);
        let commit = commit_item(
            &at,
            &remote_item("/work/docs/readme.md", false),
            "see @readme",
        )
        .expect("remote commit");
        match commit {
            CompletionCommit::RemoteRef { draft, remote_ref } => {
                assert_eq!(draft, "see readme.md ");
                assert_eq!(remote_ref.full_path, "/work/docs/readme.md");
                assert_eq!(remote_ref.display_path, "relative/leaf");
                assert_eq!(
                    remote_ref.kind,
                    crate::app_state::snapshot::AppRemoteEntryKind::File
                );
            }
            other => panic!("unexpected commit {other:?}"),
        }

        let directory = commit_item(
            &completion(AppCompletionTrigger::At, 3, 9),
            &remote_item(r"C:\work\alpha", true),
            "at @alpha",
        )
        .expect("directory commit");
        match directory {
            CompletionCommit::RemoteRef { draft, remote_ref } => {
                assert_eq!(draft, "at alpha ");
                assert_eq!(
                    remote_ref.kind,
                    crate::app_state::snapshot::AppRemoteEntryKind::Directory
                );
            }
            other => panic!("unexpected commit {other:?}"),
        }

        assert_eq!(
            commit_item(
                &at,
                &command_item("/review", AppCompletionItemKind::Skill, false),
                "@rev"
            ),
            None
        );
        let mut missing_path = remote_item("/x", false);
        missing_path.path = None;
        assert_eq!(commit_item(&at, &missing_path, "@x"), None);
    }

    #[test]
    fn slash_item_filtering_is_a_case_insensitive_prefix() {
        let items = vec![
            command_item("/review", AppCompletionItemKind::Skill, false),
            command_item("/compact", AppCompletionItemKind::Command, true),
            command_item("bug-patrol", AppCompletionItemKind::Skill, false),
        ];
        let filtered = filter_slash_items(&items, "R");
        assert_eq!(
            filtered
                .iter()
                .map(|item| item.trigger_name.as_str())
                .collect::<Vec<_>>(),
            vec!["/review"]
        );
        assert_eq!(filter_slash_items(&items, "").len(), 3);
        assert!(filter_slash_items(&items, "zzz").is_empty());
    }

    #[test]
    fn recognized_inline_tokens_matches_only_known_leading_commands_and_skills() {
        let catalog = vec![
            command_item("/review", AppCompletionItemKind::Skill, false),
            command_item("compact", AppCompletionItemKind::Command, true),
        ];
        assert_eq!(
            recognized_inline_tokens("/review check the diff", &catalog),
            vec![AppDraftInlineToken {
                start_utf16: 0,
                end_utf16: 7,
                kind: AppCompletionItemKind::Skill,
            }]
        );
        assert_eq!(
            recognized_inline_tokens("/COMPACT", &catalog),
            vec![AppDraftInlineToken {
                start_utf16: 0,
                end_utf16: 8,
                kind: AppCompletionItemKind::Command,
            }]
        );
        assert!(recognized_inline_tokens("/Users/me/file.rs", &catalog).is_empty());
        assert!(recognized_inline_tokens("/unknown arg", &catalog).is_empty());
        assert!(recognized_inline_tokens("please /review", &catalog).is_empty());
    }
}
