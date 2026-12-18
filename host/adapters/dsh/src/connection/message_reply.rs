use serde_json::{json, Value};
use whalerein_hub::{
    AdapterError, MessageInputKind, MessageReplyEvidence, NativeSessionId, WaitInput,
};

use super::DshConnection;
use crate::events::project_one;
use crate::protocol::{HistoryResult, WireSessionEvent};

enum ReplyEvent {
    User(Option<String>),
    Assistant { id: Option<String>, seq: i64 },
    TurnEnd,
}

/// Result of walking the scanned history for one submitted prompt.
#[derive(Debug, PartialEq, Eq)]
enum ReplyState {
    /// History settled the submission or proved it ambiguous.
    Settled(MessageReplyEvidence),
    /// The exact submission is admitted into a turn that has not settled yet.
    Awaiting,
    /// The submission was not observed in the scanned history.
    Unobserved,
}

impl ReplyEvent {
    fn from_wire(event: &WireSessionEvent) -> Option<Self> {
        let projected = match event.kind.as_str() {
            "user/message" if event.data["source"]["kind"].as_str() == Some("user") => {
                Self::User(event.data["source"]["rpcId"].as_str().map(str::to_owned))
            }
            "assistant/message" => Self::Assistant {
                id: project_one(event).map(|message| message.message_id),
                seq: event.seq,
            },
            "turn/end" | "session/interrupted" => Self::TurnEnd,
            _ => return None,
        };
        Some(projected)
    }
}

impl DshConnection {
    pub(super) async fn message_reply(
        &self,
        session: &NativeSessionId,
        submitted: &str,
    ) -> Result<MessageReplyEvidence, AdapterError> {
        // Read recent history at a fixed cut. Keeping only the correlation
        // facts lets us look for ambiguous submissions without retaining bodies.
        let mut pages = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..8 {
            let mut params = json!({"session_id": session.0, "limit": 200});
            if let Some(before) = cursor.take() {
                params["cursor"] = Value::String(before);
            }
            let page: HistoryResult = self.call("session.history", params).await?;
            pages.push(
                page.events
                    .iter()
                    .filter_map(ReplyEvent::from_wire)
                    .collect::<Vec<_>>(),
            );
            if !page.has_more {
                break;
            }
            cursor = Some(page.next_cursor.ok_or_else(|| {
                AdapterError::Protocol("DSH reply history did not provide a continuation".into())
            })?);
        }
        let awaiting = match reply_evidence(pages.iter().rev().flatten(), submitted) {
            ReplyState::Settled(evidence) => return Ok(evidence),
            ReplyState::Awaiting => true,
            ReplyState::Unobserved => false,
        };
        let state = self.session_state(session).await?;
        if !state.running {
            return Ok(MessageReplyEvidence::Uncertain);
        }
        // A turn that owns this exact submission can wait for an approval or a
        // question without producing committed content. Report that evidenced
        // input instead of treating the submission as merely pending, and only
        // when the submission itself is in the open turn so another operation's
        // input cannot be attributed to it.
        if awaiting {
            let pending = self.pending_input(session).await;
            if !pending.is_empty() {
                return Ok(MessageReplyEvidence::InputRequired {
                    kinds: pending
                        .into_iter()
                        .map(|input| match input {
                            WaitInput::Approval => MessageInputKind::Approval,
                            WaitInput::Question => MessageInputKind::Question,
                            WaitInput::Other => MessageInputKind::Other,
                        })
                        .collect(),
                });
            }
        }
        Ok(MessageReplyEvidence::Pending)
    }
}

/// Associate a reply only within the submitted prompt's own turn. A competing
/// human prompt can change what the next assistant message answers, and a
/// submission admitted into an unsettled turn is reported as awaiting input.
fn reply_evidence<'a>(events: impl Iterator<Item = &'a ReplyEvent>, submitted: &str) -> ReplyState {
    let mut submission_seen = false;
    let mut latest = None;
    let mut settled = None;
    for event in events {
        match event {
            ReplyEvent::User(Some(id)) if id == submitted => {
                if submission_seen {
                    return ReplyState::Settled(MessageReplyEvidence::Uncertain);
                }
                submission_seen = true;
            }
            _ if !submission_seen || settled.is_some() => {}
            ReplyEvent::Assistant { id, seq } => latest = id.as_ref().map(|id| (id, seq)),
            ReplyEvent::TurnEnd => {
                settled = Some(match latest {
                    Some((id, seq)) => MessageReplyEvidence::Committed {
                        message_id: id.clone(),
                        source_locator: format!("dsh:seq:{seq}"),
                        projection_id: "whalerein/dsh/v1".into(),
                    },
                    None => MessageReplyEvidence::Uncertain,
                });
            }
            ReplyEvent::User(_) => settled = Some(MessageReplyEvidence::Uncertain),
        }
    }
    match settled {
        Some(evidence) => ReplyState::Settled(evidence),
        None if submission_seen => ReplyState::Awaiting,
        None => ReplyState::Unobserved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_require_an_exact_submission_and_its_terminal_turn() {
        let submit = ReplyEvent::User(Some("command".into()));
        let first = ReplyEvent::Assistant {
            id: Some("interim".into()),
            seq: 3,
        };
        let last = ReplyEvent::Assistant {
            id: Some("answer".into()),
            seq: 4,
        };
        let end = ReplyEvent::TurnEnd;
        let competing = ReplyEvent::User(None);
        let duplicate = ReplyEvent::User(Some("command".into()));
        assert_eq!(
            reply_evidence([&submit, &first].into_iter(), "command"),
            ReplyState::Awaiting,
            "an admitted submission whose turn is still open awaits settlement"
        );
        assert_eq!(
            reply_evidence([&first, &end].into_iter(), "command"),
            ReplyState::Unobserved,
            "a turn that never mentions the submission cannot bind it"
        );
        assert_eq!(
            reply_evidence(
                [&submit, &first, &last, &end, &competing].into_iter(),
                "command"
            ),
            ReplyState::Settled(MessageReplyEvidence::Committed {
                message_id: "answer".into(),
                source_locator: "dsh:seq:4".into(),
                projection_id: "whalerein/dsh/v1".into(),
            }),
        );
        for events in [
            vec![&submit, &first, &competing, &last, &end],
            vec![&submit, &first, &end, &duplicate],
            vec![&submit, &end],
        ] {
            assert_eq!(
                reply_evidence(events.into_iter(), "command"),
                ReplyState::Settled(MessageReplyEvidence::Uncertain)
            );
        }
    }

    #[test]
    fn non_human_user_message_without_source_kind_is_not_treated_as_competing_prompt() {
        let events = [
            WireSessionEvent {
                seq: 1,
                kind: "user/message".into(),
                created_at_unix_ms: 10,
                data: json!({"source": {"kind": "user", "rpcId": "cmd-1"}, "content": "hi"}),
            },
            WireSessionEvent {
                seq: 2,
                kind: "assistant/message".into(),
                created_at_unix_ms: 20,
                data: json!({"message": {"id": "a1", "content": [{"type": "text", "text": "answer"}]}}),
            },
            // Injected non-human user/message lacking source.kind must be ignored
            // (matching events::project_one).
            WireSessionEvent {
                seq: 3,
                kind: "user/message".into(),
                created_at_unix_ms: 25,
                data: json!({"source": {}, "content": "system context"}),
            },
            WireSessionEvent {
                seq: 4,
                kind: "turn/end".into(),
                created_at_unix_ms: 30,
                data: json!({}),
            },
        ];
        let projected: Vec<ReplyEvent> = events.iter().filter_map(ReplyEvent::from_wire).collect();
        let evidence = reply_evidence(projected.iter(), "cmd-1");
        assert!(
            matches!(
                evidence,
                ReplyState::Settled(MessageReplyEvidence::Committed { ref message_id, .. })
                    if message_id == "a1"
            ),
            "expected Committed(a1), got {evidence:?}"
        );
    }
}
