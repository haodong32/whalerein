//! Normalized history paging.
//!
//! RFC v1 hands the adapter logical messages plus an opaque continuation
//! cursor. Every aggregation decision (turn folding, retry notices, byte
//! trimming, projected cursors) belongs to the product plugin, so this module
//! only maps the native cut/position parameters and enforces the Hub message
//! bound.

use serde_json::json;
use whalerein_hub::{AdapterError, HistoryCursor, HistoryMessage, HistoryPage, NativeSessionId};

use super::{history_cursor, AppServerConnection};
use crate::protocol::HistoryResult;

impl AppServerConnection {
    pub(super) async fn history_at(
        &self,
        session: &NativeSessionId,
        cursor: Option<HistoryCursor>,
        cut: Option<HistoryCursor>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<HistoryPage, AdapterError> {
        let limit = limit.clamp(1, 500);
        let mut params = json!({"session_id": session.0, "limit": limit});
        if let Some(cut) = cut {
            // A cut is the native head position (`seq:<n>`) a previous page was
            // read at. Positional cursors stay opaque otherwise: the plugin
            // owns their format and continuation semantics.
            if !matches!(cut.0.as_str(), "history-start" | "history-end") {
                params["through_seq"] = json!(sequence(&cut.0, "invalid history cut")?);
            }
        }
        if let Some(cursor) = cursor {
            params["cursor"] = json!(cursor.0);
        }
        if max_bytes > 0 {
            params["max_bytes"] = json!(max_bytes);
        }
        let result: HistoryResult = self.call("session.history", params).await?;
        if result.projection_id != self.spec.projection {
            return Err(AdapterError::Protocol(
                "App Server history projection changed".into(),
            ));
        }
        if result.has_more && result.next_cursor.is_none() {
            return Err(AdapterError::Protocol(
                "App Server history did not provide a continuation".into(),
            ));
        }
        let messages: Vec<HistoryMessage> = result.messages.into_iter().map(Into::into).collect();
        // Hub enforces the per-read message bound; writing an over-bound page
        // would break the ReadHistory contract, so fail explicitly instead.
        if messages.len() > limit {
            return Err(AdapterError::ResponseTooLarge);
        }
        Ok(HistoryPage {
            messages,
            head_cursor: result.head_seq.map(history_cursor),
            next_cursor: result.next_cursor.map(HistoryCursor),
            complete: !result.has_more,
        })
    }
}

/// Decode the native sequence position carried by a cut cursor.
fn sequence(cursor: &str, error: &'static str) -> Result<i64, AdapterError> {
    cursor
        .strip_prefix("seq:")
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| AdapterError::Protocol(error.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn cuts_must_name_a_native_sequence_position() {
        assert_eq!(sequence("seq:42", "invalid history cut").unwrap(), 42);
        for cursor in ["42", "plugin-projected:3:2:0", "seq:not-a-number", ""] {
            assert!(matches!(
                sequence(cursor, "invalid history cut"),
                Err(AdapterError::Protocol(_))
            ));
        }
    }

    /// Keep the helper import exercised so the native cut stays a pass-through.
    #[test]
    fn history_cut_params_are_native_positions() {
        let value: Value = json!({"through_seq": sequence("seq:7", "cut").unwrap()});
        assert_eq!(value["through_seq"], 7);
    }
}
