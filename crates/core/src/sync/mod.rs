//! The only writer of committed conversation views. Native source positions
//! remain opaque; previews are handled by the in-memory conversation reducer.
use crate::api::{CoreError, CoreResult, HostInfo, SessionSummary};
use crate::cache::Cache;
use crate::security::{EventAad, SecureChannel};
use crate::session::SessionKey;
use prost::Message;
use std::sync::Arc;
use whalerein_proto::{
    EventEnvelope, EventPayload, HistoryBatch, HistoryPage, MessageUpsert, SessionUpdate,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncState {
    Idle,
    Syncing,
    Synced,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchOutcome {
    Applied,
    Duplicate,
    Gap,
}
pub struct SyncService {
    cache: Arc<Cache>,
}
impl SyncService {
    pub fn new(cache: Arc<Cache>) -> Self {
        Self { cache }
    }
    pub fn store_hosts(&self, hosts: &[HostInfo]) -> CoreResult<()> {
        Ok(self.cache.put_hosts(hosts)?)
    }
    pub fn update_host_display_names(&self, names: &[(String, String)]) -> CoreResult<()> {
        Ok(self.cache.update_host_display_names(names)?)
    }
    /// Last known Host directory, used when Access is unreachable.
    pub fn load_hosts(&self) -> CoreResult<Vec<HostInfo>> {
        Ok(self.cache.load_hosts()?)
    }
    pub fn store_sessions(
        &self,
        host: &str,
        sessions: &[SessionSummary],
        source: &str,
        complete: bool,
    ) -> CoreResult<()> {
        Ok(self.cache.put_sessions(host, sessions, source, complete)?)
    }
    pub fn load_sessions(&self, host: &str) -> CoreResult<Vec<SessionSummary>> {
        Ok(self.cache.load_sessions(host)?)
    }
    pub fn cursor(&self, key: &SessionKey) -> CoreResult<Option<String>> {
        Ok(self.cache.history_cursor(key)?)
    }
    pub(crate) fn history_view(
        &self,
        key: &SessionKey,
    ) -> CoreResult<Option<crate::cache::HistoryView>> {
        Ok(self.cache.history_view(key)?)
    }
    pub fn history_message_ids(&self, key: &SessionKey) -> CoreResult<Vec<String>> {
        Ok(self.cache.history_message_ids(key)?)
    }
    pub fn discard_stage(&self, key: &SessionKey) -> CoreResult<()> {
        Ok(self.cache.discard_history_stage(key)?)
    }
    pub fn next_message(
        &self,
        key: &SessionKey,
        after: i64,
    ) -> CoreResult<Option<(i64, MessageUpsert)>> {
        Ok(self.cache.next_history_message(key, after)?)
    }
    pub fn apply_page(&self, key: &SessionKey, page: &HistoryPage) -> CoreResult<bool> {
        if page.session.as_ref() != Some(&key.into())
            || page.cut_cursor.is_empty()
            || page.cut_cursor.len() > 4096
        {
            return Err(CoreError::Security("history scope or cut mismatch".into()));
        }
        validate_batch(
            page.batch
                .as_ref()
                .ok_or_else(|| CoreError::Security("missing history batch".into()))?,
        )?;
        Ok(self.cache.apply_history_page(page)?)
    }
    pub fn apply_batch(&self, key: &SessionKey, batch: &HistoryBatch) -> CoreResult<BatchOutcome> {
        validate_batch(batch)?;
        match self.cache.apply_history_batch(key, batch) {
            Ok(true) => Ok(BatchOutcome::Applied),
            Ok(false) => Ok(BatchOutcome::Duplicate),
            Err(crate::cache::CacheError::HistoryGap)
            | Err(crate::cache::CacheError::ProjectionMismatch) => Ok(BatchOutcome::Gap),
            Err(error) => Err(error.into()),
        }
    }
}

/// One decrypted event is a content update, a Host-authored terminal close, or
/// a non-fatal replay-window disposition for one observation.
#[derive(Debug)]
pub(crate) enum OpenedEvent {
    Update(SessionUpdate),
    Closed(whalerein_proto::WatchClosed),
    CatalogChanged(whalerein_proto::HostCatalogChanged),
    /// The AEAD counter was already accepted (e.g. reconnect or outbox redelivery).
    Duplicate,
    /// The AEAD counter fell behind the channel's 128-frame receive window.
    StaleCounter,
}

/// Decrypt and scope-check one typed event without touching the cache.
///
/// Question-only observation uses this path, so a missing or failing local
/// history cache cannot hide questions.
pub(crate) fn open_event(
    channel: &SecureChannel,
    envelope: &EventEnvelope,
) -> CoreResult<OpenedEvent> {
    if envelope.device_id != channel.device_id()
        || envelope.host_id != channel.host_id()
        || envelope.channel_id != channel.channel_id()
    {
        return Err(CoreError::ChannelMismatch);
    }
    let aad = EventAad {
        host_id: &envelope.host_id,
        device_id: &envelope.device_id,
        channel_id: &envelope.channel_id,
        created_at_unix_ms: envelope.created_at_unix_ms,
    };
    let frame = whalerein_proto::EncryptedFrame {
        channel_id: envelope.channel_id.clone(),
        nonce: envelope.nonce.clone(),
        ciphertext: envelope.ciphertext.clone(),
    };
    let bytes = match channel.open_event(&aad, &frame) {
        Ok(bytes) => bytes,
        Err(crate::security::SecurityError::ReplayDetected) => return Ok(OpenedEvent::Duplicate),
        Err(crate::security::SecurityError::StaleCounter) => return Ok(OpenedEvent::StaleCounter),
        Err(error) => return Err(error.into()),
    };
    let payload = EventPayload::decode(bytes.as_slice())
        .map_err(|_| CoreError::Security("invalid typed payload".into()))?;
    if let Some(closed) = payload.watch_closed {
        if closed.watch_id.is_empty()
            || closed.reason.is_empty()
            || closed
                .session
                .as_ref()
                .is_none_or(|key| key.host_id != channel.host_id() || key.session_id.is_empty())
        {
            return Err(CoreError::Security("invalid watch close scope".into()));
        }
        return Ok(OpenedEvent::Closed(closed));
    }
    if let Some(changed) = payload.catalog_changed {
        return Ok(OpenedEvent::CatalogChanged(changed));
    }
    let update = payload
        .update
        .ok_or_else(|| CoreError::Security("missing typed update".into()))?;
    if update
        .session
        .as_ref()
        .is_none_or(|key| key.host_id != channel.host_id() || key.session_id.is_empty())
        || update.payload.is_none()
    {
        return Err(CoreError::Security("invalid typed update scope".into()));
    }
    Ok(OpenedEvent::Update(update))
}

pub(crate) fn validate_batch(batch: &HistoryBatch) -> CoreResult<()> {
    if batch.from_cursor.is_empty()
        || batch.to_cursor.is_empty()
        || batch.from_cursor.len() > 4096
        || batch.to_cursor.len() > 4096
        || batch.batch_id.is_empty()
        || batch.batch_id.len() > 128
        || batch.projection_id.is_empty()
        || batch.projection_id.len() > 128
        || batch.changes.len() > 1000
        || (batch.from_cursor == batch.to_cursor && !batch.changes.is_empty())
    {
        return Err(CoreError::Security("invalid history interval".into()));
    }
    for change in &batch.changes {
        let message = change
            .message
            .as_ref()
            .ok_or_else(|| CoreError::Security("missing message".into()))?;
        validate_message(message)?;
    }
    Ok(())
}

/// Shared canonical-message validation used by sync and independent history.
pub(crate) fn validate_message(message: &whalerein_proto::ConversationMessage) -> CoreResult<()> {
    if message.message_id.is_empty()
        || message.message_id.len() > 512
        || message.blocks.len() > 1000
        || whalerein_proto::MessageRole::try_from(message.role).is_err()
        || message.role == 0
        || message
            .blocks
            .iter()
            .any(|block| block.block_id.is_empty() || block.content.is_none())
    {
        return Err(CoreError::Security("invalid normalized message".into()));
    }
    for block in &message.blocks {
        if let Some(whalerein_proto::content_block::Content::ToolActivity(activity)) =
            &block.content
        {
            if activity.call_id.is_empty() || activity.call_id.len() > 128 {
                return Err(CoreError::Security("invalid tool activity identity".into()));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use whalerein_proto::{ContentBlock, MessageRole, TextContent};

    fn message(id: &str) -> whalerein_proto::ConversationMessage {
        whalerein_proto::ConversationMessage {
            message_id: id.into(),
            role: MessageRole::Assistant as i32,
            blocks: vec![ContentBlock {
                block_id: "text".into(),
                content: Some(whalerein_proto::content_block::Content::Text(TextContent {
                    text: "fixture".into(),
                })),
            }],
            ..Default::default()
        }
    }

    fn batch() -> HistoryBatch {
        HistoryBatch {
            from_cursor: "1".into(),
            to_cursor: "2".into(),
            batch_id: "batch".into(),
            projection_id: "projection".into(),
            changes: vec![MessageUpsert {
                message: Some(message("message")),
                ..Default::default()
            }],
        }
    }

    #[test]
    #[allow(clippy::type_complexity)]
    fn history_batch_validation_rejects_each_invalid_interval_field() {
        validate_batch(&batch()).unwrap();
        let cases: Vec<(&str, Box<dyn Fn(&mut HistoryBatch)>)> = vec![
            (
                "invalid history interval",
                Box::new(|b| b.from_cursor.clear()),
            ),
            (
                "invalid history interval",
                Box::new(|b| b.to_cursor.clear()),
            ),
            (
                "invalid history interval",
                Box::new(|b| b.from_cursor = "x".repeat(4097)),
            ),
            (
                "invalid history interval",
                Box::new(|b| b.to_cursor = "x".repeat(4097)),
            ),
            ("invalid history interval", Box::new(|b| b.batch_id.clear())),
            (
                "invalid history interval",
                Box::new(|b| b.batch_id = "x".repeat(129)),
            ),
            (
                "invalid history interval",
                Box::new(|b| b.projection_id.clear()),
            ),
            (
                "invalid history interval",
                Box::new(|b| b.projection_id = "x".repeat(129)),
            ),
            (
                "invalid history interval",
                Box::new(|b| b.to_cursor = b.from_cursor.clone()),
            ),
            ("missing message", Box::new(|b| b.changes[0].message = None)),
        ];
        for (expected, mutate) in cases {
            let mut batch = batch();
            mutate(&mut batch);
            let error = validate_batch(&batch).unwrap_err();
            assert!(
                matches!(&error, CoreError::Security(message) if message.contains(expected)),
                "{expected}: {error:?}"
            );
        }
    }

    #[test]
    #[allow(clippy::type_complexity)]
    fn canonical_message_validation_rejects_identity_and_block_errors() {
        validate_message(&message("message")).unwrap();
        let cases: Vec<(&str, Box<dyn Fn(&mut whalerein_proto::ConversationMessage)>)> = vec![
            (
                "invalid normalized message",
                Box::new(|m| m.message_id.clear()),
            ),
            (
                "invalid normalized message",
                Box::new(|m| m.message_id = "x".repeat(513)),
            ),
            ("invalid normalized message", Box::new(|m| m.role = 0)),
            (
                "invalid normalized message",
                Box::new(|m| m.blocks[0].block_id.clear()),
            ),
            (
                "invalid normalized message",
                Box::new(|m| m.blocks[0].content = None),
            ),
            (
                "invalid tool activity identity",
                Box::new(|m| {
                    m.blocks[0].content =
                        Some(whalerein_proto::content_block::Content::ToolActivity(
                            whalerein_proto::ToolActivity::default(),
                        ));
                }),
            ),
        ];
        for (expected, mutate) in cases {
            let mut message = message("message");
            mutate(&mut message);
            let error = validate_message(&message).unwrap_err();
            assert!(
                matches!(&error, CoreError::Security(text) if text.contains(expected)),
                "{expected}: {error:?}"
            );
        }
    }

    #[test]
    fn open_event_classifies_duplicate_and_stale_frames_without_failing() {
        let device_channel = SecureChannel::from_keys(
            crate::security::channel::ChannelKeys::from_split(([7u8; 32], [9u8; 32])),
            "chan-1",
            "host-1",
            "device-1",
        )
        .unwrap();

        let seal = |created_at_unix_ms: i64| {
            let payload = EventPayload {
                update: Some(SessionUpdate {
                    watch_id: "watch-1".into(),
                    session: Some(whalerein_proto::SessionKey {
                        host_id: "host-1".into(),
                        session_id: "session-1".into(),
                    }),
                    payload: Some(whalerein_proto::session_update::Payload::Reset(
                        whalerein_proto::HistoryReset {
                            reason: "reset".into(),
                        },
                    )),
                }),
                watch_closed: None,
                catalog_changed: None,
            };
            let aad = EventAad {
                host_id: "host-1",
                device_id: "device-1",
                channel_id: device_channel.channel_id(),
                created_at_unix_ms,
            };
            let frame = device_channel
                .seal_event(&aad, &payload.encode_to_vec())
                .unwrap();
            EventEnvelope {
                host_id: "host-1".into(),
                device_id: "device-1".into(),
                channel_id: frame.channel_id,
                created_at_unix_ms,
                nonce: frame.nonce,
                ciphertext: frame.ciphertext,
                ..Default::default()
            }
        };

        let first = seal(1);
        let delayed = seal(2);
        assert!(matches!(
            open_event(&device_channel, &first).unwrap(),
            OpenedEvent::Update(_)
        ));
        assert!(matches!(
            open_event(&device_channel, &first).unwrap(),
            OpenedEvent::Duplicate
        ));

        // Advance past the receive window before delivering `delayed`.
        for index in 0..(whalerein_crypto::REPLAY_WINDOW as i64 + 2) {
            let envelope = seal(10 + index);
            assert!(matches!(
                open_event(&device_channel, &envelope).unwrap(),
                OpenedEvent::Update(_)
            ));
        }
        assert!(matches!(
            open_event(&device_channel, &delayed).unwrap(),
            OpenedEvent::StaleCounter
        ));
    }

    #[test]
    fn open_event_decodes_a_catalog_invalidation_without_an_update() {
        // The new Host sends catalog-only payloads to clients that advertised
        // `ChannelHello.catalog_changed_events`; the reader must classify them
        // instead of demanding a watch-scoped update.
        let channel = SecureChannel::from_keys(
            crate::security::channel::ChannelKeys::from_split(([7u8; 32], [9u8; 32])),
            "chan-1",
            "host-1",
            "device-1",
        )
        .unwrap();
        let aad = EventAad {
            host_id: "host-1",
            device_id: "device-1",
            channel_id: channel.channel_id(),
            created_at_unix_ms: 11,
        };
        let payload = EventPayload {
            update: None,
            watch_closed: None,
            catalog_changed: Some(whalerein_proto::HostCatalogChanged { version: 42 }),
        };
        let frame = channel.seal_event(&aad, &payload.encode_to_vec()).unwrap();
        let envelope = EventEnvelope {
            host_id: "host-1".into(),
            device_id: "device-1".into(),
            channel_id: frame.channel_id,
            created_at_unix_ms: 11,
            nonce: frame.nonce,
            ciphertext: frame.ciphertext,
            ..Default::default()
        };
        match open_event(&channel, &envelope).unwrap() {
            OpenedEvent::CatalogChanged(changed) => assert_eq!(changed.version, 42),
            other => panic!("catalog invalidation classified as {other:?}"),
        }
    }
}
