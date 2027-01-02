use super::test_support::{authorize_extra_host, core, key};
use super::*;
use crate::api::test_support::FakeAccess;
use crate::api::OnlineStatus;
use crate::api::PairingDecision;

#[tokio::test]
async fn returns_runtime_state_and_populates_host_session_and_event_cache() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    assert_eq!(core.data_dir(), dir.path());
    assert_eq!(
        core.connection_snapshot("host-1")
            .map(|snapshot| snapshot.state)
            .unwrap_or(ConnectionState::Disconnected),
        ConnectionState::Disconnected
    );
    assert!(core.metrics().is_empty());
    assert!(format!("{:?}", core.options).contains("CoreOptions"));
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    assert_eq!(core.access_address(), Some(access.url().to_string()));

    // get_host before hosts() exercises the network fallback.
    let host = core.get_host("host-1").await.unwrap();
    assert_eq!(host.host_id, "host-1");
    assert!(matches!(
        core.get_host("missing").await,
        Err(CoreError::NotFound(_))
    ));
    assert!(core.is_paired());

    let hosts = core.list_hosts().await.unwrap();
    assert_eq!(hosts.len(), 1);
    let sessions = core.list_sessions("host-1").await.unwrap();
    assert_eq!(sessions.sessions.len(), 1);
    assert!(!core.runtime().metrics().is_empty());
    assert_eq!(core.cached_sessions("host-1").unwrap().len(), 1);
    assert_eq!(
        core.cached_session_agent("host-1", "session-1")
            .unwrap()
            .as_deref(),
        Some("test-agent")
    );
    let emitted = core
        .sync_session(&key("host-1", "session-1"))
        .await
        .unwrap();
    assert_eq!(emitted, 1);
    assert_eq!(
        core.cached_messages(&core.session_key("session-1").await.unwrap())
            .unwrap()[0]
            .message_id,
        "message-1"
    );
    assert_eq!(
        core.approval_digest_hex("a", "s", "Write", "c", "r", "", "", "", "unavailable", 1, 2)
            .len(),
        64
    );
    let config = core.current_config().unwrap();
    let settings = core.ws_settings(&config).unwrap();
    let ws_url = url::Url::parse(&access.ws.url()).unwrap();
    assert_eq!(settings.endpoint.port(), ws_url.port());
    assert_eq!(settings.endpoint.path(), whalerein_endpoint::WS_PATH);
    assert!(!settings.endpoint.scheme().eq("wss"));
    let session = core.get_session(&key("host-1", "session-1")).await.unwrap();
    assert_eq!(session.title, "test session");
}

#[tokio::test]
async fn sessions_fall_back_to_the_cache_when_the_host_is_offline() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let _ = core.sessions("host-1").await.unwrap();
    access.host.lock().unwrap().host_online = false;
    let sessions = core.sessions("host-1").await.unwrap();
    assert_eq!(sessions.source, "cache");
    assert!(!sessions.complete);
    assert_eq!(sessions.sessions[0].session_id, "session-1");
}

#[tokio::test]
async fn cold_session_details_read_writes_through_the_agent_mapping() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let key = key("host-1", "session-1");
    assert_eq!(
        core.cached_session_agent("host-1", "session-1").unwrap(),
        None
    );

    let summary = core.get_session(&key).await.unwrap();
    assert_eq!(summary.instance_id, "test-agent");
    assert_eq!(
        core.cached_session_agent("host-1", "session-1")
            .unwrap()
            .as_deref(),
        Some("test-agent"),
        "GetSession must write the session→Agent mapping through the cache"
    );
}

#[tokio::test]
async fn cached_recent_messages_reads_paged_recent_history_when_full_cache_is_empty() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let session_key = key("host-1", "session-1");
    assert!(core.cached_messages(&session_key).unwrap().is_empty());
    assert!(core
        .cached_recent_messages(&session_key)
        .unwrap()
        .is_empty());

    let recent = whalerein_proto::HistoryPage {
        session: Some(whalerein_proto::SessionKey::from(&session_key)),
        projection_id: "proj-1".into(),
        cut_cursor: "cur-1".into(),
        complete: true,
        snapshot: false,
        source: whalerein_proto::HistorySource::Online as i32,
        batch: Some(whalerein_proto::HistoryBatch {
            batch_id: "batch-1".into(),
            projection_id: "proj-1".into(),
            from_cursor: "cur-0".into(),
            to_cursor: "cur-1".into(),
            changes: vec![whalerein_proto::MessageUpsert {
                message: Some(whalerein_proto::ConversationMessage {
                    message_id: "recent-msg-1".into(),
                    role: whalerein_proto::MessageRole::Assistant as i32,
                    blocks: vec![whalerein_proto::ContentBlock {
                        block_id: "b-1".into(),
                        content: Some(whalerein_proto::content_block::Content::Text(
                            whalerein_proto::TextContent {
                                text: "cached reply".into(),
                            },
                        )),
                    }],
                    ..Default::default()
                }),
                origin: None,
            }],
        }),
        ..Default::default()
    };
    core.cache()
        .unwrap()
        .store_recent_history(&session_key, &recent)
        .unwrap();

    // Full-sync cache stays empty while mobile paged recent cache is readable immediately.
    assert!(core.cached_messages(&session_key).unwrap().is_empty());
    let messages = core.cached_recent_messages(&session_key).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].message_id, "recent-msg-1");
}

#[tokio::test]
async fn a_confirmed_service_denial_never_serves_cached_sessions_as_authorized() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    assert_eq!(core.sessions("host-1").await.unwrap().source, "remote");

    // A confirmed service denial is not an ordinary transport loss. The primed
    // cache must not be presented as an authorized fallback.
    access.host.lock().unwrap().revoked = true;
    let error = core.sessions("host-1").await.unwrap_err();
    assert!(!matches!(error, CoreError::HostOffline), "{error:?}");
    assert!(matches!(error, CoreError::Revoked), "{error:?}");

    // The same denial fences a cached session action instead of replaying it,
    // but it does not retire the local pairing or its cached private rows.
    assert!(core
        .send_message(&key("host-1", "session-1"), "hello")
        .await
        .is_err());
    assert!(core.is_paired());
    assert!(!core.runtime().is_revoked());
    assert_eq!(
        core.local_revocation_state().unwrap(),
        Some("revocation_pending")
    );
    assert!(dir.path().join("cache.sqlite3").exists());

    // Recovered service admission reconciles the observation and the cache is
    // no longer needed as an unverified fallback.
    access.host.lock().unwrap().revoked = false;
    assert_eq!(core.hosts().await.unwrap().len(), 1);
    let recovered = core.sessions("host-1").await.unwrap();
    assert_eq!(recovered.source, "remote");
    assert_eq!(recovered.sessions[0].session_id, "session-1");
    assert_eq!(core.local_revocation_state().unwrap(), None);
}

#[tokio::test]
async fn a_host_directory_listing_never_enrolls_or_authorizes_a_host() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().extra_host = true;
    let hosts = core.hosts().await.unwrap();
    assert_eq!(hosts.len(), 2, "discovery may list the advertised Host");
    let config = core.current_config().unwrap();
    assert!(
        !config.host_fingerprints.contains_key("host-2"),
        "listing alone does not pin the other Host"
    );
    assert!(matches!(
        core.sessions("host-2").await,
        Err(CoreError::NotFound(_))
    ));
    assert!(
        core.session_key("session-1").await.is_err(),
        "an overlapping Session ID never silently runs on the listed-but-unauthorized Host"
    );
}

#[tokio::test]
async fn send_without_a_cached_session_uses_the_paired_host() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let handle = core
        .send_message(&key("host-1", "session-1"), "hello")
        .await
        .unwrap();
    assert_eq!(handle.status, OnlineStatus::Succeeded);
    let report = core.doctor().unwrap();
    assert_eq!(report.commands.non_terminal, 0);
}

#[tokio::test]
async fn pairing_initializes_one_cache_key_for_concurrent_core_instances() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (first, secrets) = core(dir.path());
    first
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let key_name = keys::cache_key(&first.require_config().unwrap().device_id);
    let before = secrets.load(&key_name).unwrap().unwrap();
    assert_eq!(before.len(), 32);
    let second = Core::new(first.options.clone()).unwrap();
    let options = first.options.clone();
    let a = std::thread::spawn(move || {
        first.sync_service().unwrap().store_sessions(
            "host-a",
            &[SessionSummary::from(whalerein_proto::SessionSummary {
                session_id: "s".into(),
                ..Default::default()
            })],
            "remote",
            true,
        )
    });
    let b = std::thread::spawn(move || {
        second.sync_service().unwrap().store_sessions(
            "host-b",
            &[SessionSummary::from(whalerein_proto::SessionSummary {
                session_id: "s".into(),
                ..Default::default()
            })],
            "remote",
            true,
        )
    });
    assert!(a.join().unwrap().is_ok());
    assert!(b.join().unwrap().is_ok());
    assert_eq!(secrets.load(&key_name).unwrap().unwrap(), before);
    let reopened = Core::new(options).unwrap();
    assert_eq!(reopened.cached_sessions("host-a").unwrap().len(), 1);
    assert_eq!(reopened.cached_sessions("host-b").unwrap().len(), 1);
}

#[tokio::test]
async fn missing_legacy_cache_key_cannot_be_created_without_the_profile_lock() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (client, secrets) = core(dir.path());
    client
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let name = keys::cache_key(&client.require_config().unwrap().device_id);
    secrets.delete(&name).unwrap();
    let guard = client.identity_lock().unwrap();
    assert!(matches!(
        client.cached_sessions("host-1"),
        Err(CoreError::Conflict(_))
    ));
    assert!(secrets.load(&name).unwrap().is_none());
    drop(guard);
    assert!(client.cached_sessions("host-1").is_ok());
}

#[tokio::test]
async fn send_waits_through_an_accepted_result_until_the_host_settles() {
    let access = FakeAccess::start().await;
    access.host.lock().unwrap().pending_result_polls = 1;
    let dir = tempfile::tempdir().unwrap();
    let (client, _) = core(dir.path());
    client
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let result = client
        .send_message(&key("host-1", "session-1"), "")
        .await
        .unwrap();
    assert_eq!(result.status, OnlineStatus::Succeeded);
    assert!(result.message_id.is_some());
    assert_eq!(access.host.lock().unwrap().pending_result_polls, 0);
}

#[tokio::test]
async fn an_accepted_send_returns_the_later_failure_instead_of_success() {
    let access = FakeAccess::start().await;
    {
        let mut host = access.host.lock().unwrap();
        host.pending_result_polls = 1;
        host.settled_command_status = whalerein_proto::OnlineStatus::Failed;
    }
    let dir = tempfile::tempdir().unwrap();
    let (client, _) = core(dir.path());
    client
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let error = client
        .send_message(&key("host-1", "session-1"), "")
        .await
        .unwrap_err();
    assert!(!matches!(error, CoreError::UnknownResult));
    assert_eq!(access.host.lock().unwrap().pending_result_polls, 0);
}

#[tokio::test]
async fn session_scope_checks_live_authorization_after_reopen() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    assert_eq!(
        core.session_key("session-1").await.unwrap().host_id,
        "host-1"
    );
    assert!(matches!(
        core.scoped_session_key("other", "session-1").await,
        Err(CoreError::NotFound(_))
    ));
    drop(core);
    let reopened = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets,
    })
    .unwrap();
    assert_eq!(
        reopened.session_key("session-1").await.unwrap().host_id,
        "host-1"
    );
    assert!(matches!(
        reopened.scoped_session_key("other", "session-1").await,
        Err(CoreError::NotFound(_))
    ));
}

#[tokio::test]
async fn routing_requires_live_unique_match_across_authorized_hosts() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().extra_host = true;
    authorize_extra_host(&core);
    assert!(matches!(
        core.session_key("session-1").await,
        Err(CoreError::Conflict(_))
    ));
    drop(core);
    let reopen = || {
        Core::new(CoreOptions {
            data_dir: dir.path().to_path_buf(),
            secrets: secrets.clone(),
        })
        .unwrap()
    };
    let core = reopen();
    assert!(matches!(
        core.session_key("session-1").await,
        Err(CoreError::Conflict(_))
    ));
    drop(core);
    let core = reopen();
    assert_eq!(
        core.scoped_session_key("host-2", "session-1")
            .await
            .unwrap()
            .host_id,
        "host-2"
    );
    access.host.lock().unwrap().extra_host_session = "different".into();
    assert_eq!(
        core.session_key("session-1").await.unwrap().host_id,
        "host-1"
    );
    drop(core);
    let core = reopen();
    access.host.lock().unwrap().extra_host_online = false;
    assert!(matches!(
        core.session_key("session-1").await,
        Err(CoreError::Unavailable(_))
    ));
}

#[tokio::test]
async fn attachment_cache_persists_verified_copies_and_self_heals_missing_files() {
    use crate::api::{AttachmentCacheWrite, CachedAttachmentRecord};
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let attachment_dir = dir.path().join("caches").join("attachments");
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    // No directory configured: memory-only clients see an empty cache.
    assert!(core.attachment_cache_dir().is_none());
    assert!(core.cached_attachments().unwrap().is_empty());
    let core = core.configure_attachment_cache_dir(Some(attachment_dir.clone()));
    assert_eq!(
        core.attachment_cache_dir(),
        Some(attachment_dir.as_path()),
        "the configured directory is created and owned by Core"
    );

    let key = core.session_key("session-1").await.unwrap();
    let cache_key = "a".repeat(64);
    let file = attachment_dir.join(format!("{cache_key}.png"));
    std::fs::write(&file, b"verified-bytes").unwrap();
    core.record_cached_attachment(&AttachmentCacheWrite {
        host_id: key.host_id.clone(),
        session_id: key.session_id.clone(),
        cache_key: cache_key.clone(),
        ext: "png".into(),
        media_type: "image/png".into(),
        bytes: 14,
        sha256: "b".repeat(64),
    })
    .unwrap();
    let rows: Vec<CachedAttachmentRecord> = core.cached_attachments().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].cache_key, cache_key);
    assert_eq!(rows[0].local_path, file.to_string_lossy());
    assert_eq!(rows[0].bytes, 14);
    assert_eq!(rows[0].media_type, "image/png");

    // Touch and forget keep the row and the file in sync.
    core.touch_cached_attachment(&key, &cache_key).unwrap();
    core.forget_cached_attachment(&key, &cache_key).unwrap();
    assert!(core.cached_attachments().unwrap().is_empty());
    assert!(!file.exists(), "forgetting a copy deletes its file");
    core.forget_cached_attachment(&key, &cache_key).unwrap();

    // A reclaimed file is self-healed: the row disappears, the copy is gone.
    std::fs::write(&file, b"verified-bytes").unwrap();
    core.record_cached_attachment(&AttachmentCacheWrite {
        host_id: key.host_id.clone(),
        session_id: key.session_id.clone(),
        cache_key: cache_key.clone(),
        ext: "png".into(),
        media_type: "image/png".into(),
        bytes: 14,
        sha256: "b".repeat(64),
    })
    .unwrap();
    assert_eq!(core.cached_attachments().unwrap().len(), 1);
    std::fs::remove_file(&file).unwrap();
    assert!(
        core.cached_attachments().unwrap().is_empty(),
        "a row whose file the system reclaimed must be dropped"
    );
    assert!(!file.exists());

    // An over-budget write evicts older copies and deletes their files.
    let small_key = "c".repeat(64);
    let small_file = attachment_dir.join(format!("{small_key}.png"));
    std::fs::write(&small_file, b"x").unwrap();
    core.record_cached_attachment(&AttachmentCacheWrite {
        host_id: key.host_id.clone(),
        session_id: key.session_id.clone(),
        cache_key: small_key.clone(),
        ext: "png".into(),
        media_type: "image/png".into(),
        bytes: 1,
        sha256: "d".repeat(64),
    })
    .unwrap();
    let huge_key = "e".repeat(64);
    let huge_file = attachment_dir.join(format!("{huge_key}.png"));
    std::fs::write(&huge_file, b"x").unwrap();
    core.record_cached_attachment(&AttachmentCacheWrite {
        host_id: key.host_id.clone(),
        session_id: key.session_id.clone(),
        cache_key: huge_key.clone(),
        ext: "png".into(),
        media_type: "image/png".into(),
        // Claim the whole budget so small_key (1 byte) + huge_key exceeds the
        // budget: the commit under test is protected, so the older copy is
        // evicted while huge_key remains within budget for later hydration and
        // host-clear verification.
        bytes: crate::cache::ATTACHMENT_CACHE_BYTES,
        sha256: "f".repeat(64),
    })
    .unwrap();
    assert!(!small_file.exists(), "the LRU copy's file is deleted");
    assert!(huge_file.exists(), "the committing copy is protected");
    assert_eq!(core.cached_attachments().unwrap().len(), 1);
    assert!(
        huge_file.exists(),
        "cached_attachments must keep files for returned records"
    );

    // Host removal sweeps the row and the file.
    core.clear_cached_attachments_for_hosts(std::slice::from_ref(&key.host_id))
        .unwrap();
    assert!(core.cached_attachments().unwrap().is_empty());
    assert!(!huge_file.exists());
}

// -- Pass 4 Core pairing/attachments: BUG-062 revocation cache sweep ---------

#[tokio::test]
async fn revocation_and_reset_sweep_verified_attachment_cache_files() {
    use crate::api::AttachmentCacheWrite;
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let attachment_dir = dir.path().join("caches").join("attachments");
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let core = core.configure_attachment_cache_dir(Some(attachment_dir.clone()));
    let key = core.session_key("session-1").await.unwrap();
    let cache_key = "a".repeat(64);
    let file = attachment_dir.join(format!("{cache_key}.png"));
    let write = AttachmentCacheWrite {
        host_id: key.host_id.clone(),
        session_id: key.session_id.clone(),
        cache_key: cache_key.clone(),
        ext: "png".into(),
        media_type: "image/png".into(),
        bytes: 14,
        sha256: "b".repeat(64),
    };
    std::fs::write(&file, b"verified-bytes").unwrap();
    core.record_cached_attachment(&write).unwrap();
    assert!(file.exists());

    // Normal reset while the cache database is available still sweeps both the
    // row and its verified bytes.
    core.clear_cached_attachments().unwrap();
    assert!(!file.exists(), "normal clear sweeps verified files");
    assert!(core.cached_attachments().unwrap().is_empty());

    // Recreate a verified copy, then run the real revocation cleanup. The
    // revocation writes a confirmed marker and unlinks the cache database, so
    // the attachment sweep must not depend on reopening `self.cache()`.
    std::fs::write(&file, b"verified-bytes").unwrap();
    core.record_cached_attachment(&write).unwrap();
    assert!(core.cached_attachments().unwrap().len() == 1);
    assert!(file.exists());
    match core.revoke().await {
        Ok(_) => {}
        Err(error) => panic!("revocation failed: {error:?}"),
    }
    assert!(
        !file.exists(),
        "revocation cleanup must sweep verified attachment bytes even after the confirmed marker/cache unlink"
    );
    assert!(
        core.clear_cached_attachments().is_ok(),
        "reset sweep after revocation is idempotent and must not fail closed on the marker"
    );
    assert!(!file.exists());
    assert!(
        std::fs::read_dir(&attachment_dir)
            .map(|entries| entries.flatten().count() == 0)
            .unwrap_or(true),
        "attachment cache directory contains no verified user bytes after reset"
    );
}

#[tokio::test]
async fn bug54_cached_attachments_does_not_return_lru_evicted_records() {
    use crate::api::AttachmentCacheWrite;
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let attachment_dir = dir.path().join("caches").join("attachments");
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let core = core.configure_attachment_cache_dir(Some(attachment_dir.clone()));
    let key = core.session_key("session-1").await.unwrap();

    // Seed two files whose combined bytes exceed ATTACHMENT_CACHE_BYTES directly in
    // the cache DB (simulating an over-budget cache at open/hydration time).
    let half_plus = crate::cache::ATTACHMENT_CACHE_BYTES / 2 + 10;
    let old_key = "1".repeat(64);
    let new_key = "2".repeat(64);
    let old_file = attachment_dir.join(format!("{old_key}.png"));
    let new_file = attachment_dir.join(format!("{new_key}.png"));
    std::fs::write(&old_file, b"old-bytes").unwrap();
    std::fs::write(&new_file, b"new-bytes").unwrap();
    let cache = core.cache().unwrap();
    cache
        .put_attachment_cache(&crate::cache::AttachmentCacheRecord {
            host_id: key.host_id.clone(),
            session_id: key.session_id.clone(),
            cache_key: old_key.clone(),
            ext: "png".into(),
            media_type: "image/png".into(),
            bytes: half_plus,
            sha256: "a".repeat(64),
            created_at_unix_ms: 100,
            last_accessed_unix_ms: 100,
        })
        .unwrap();
    cache
        .put_attachment_cache(&crate::cache::AttachmentCacheRecord {
            host_id: key.host_id.clone(),
            session_id: key.session_id.clone(),
            cache_key: new_key.clone(),
            ext: "png".into(),
            media_type: "image/png".into(),
            bytes: half_plus,
            sha256: "b".repeat(64),
            created_at_unix_ms: 200,
            last_accessed_unix_ms: 200,
        })
        .unwrap();

    let live = core.cached_attachments().unwrap();
    for record in &live {
        assert!(
            std::path::Path::new(&record.local_path).is_file(),
            "cached_attachments returned an evicted record whose file was deleted: {}",
            record.local_path
        );
    }
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].cache_key, new_key);
    assert!(!old_file.exists(), "evicted file must be removed from disk");
    assert!(new_file.exists(), "surviving file must remain on disk");

    // Also verify a single over-budget record protected on write is not returned
    // after cached_attachments() evicts it.
    let huge_key = "3".repeat(64);
    let huge_file = attachment_dir.join(format!("{huge_key}.png"));
    std::fs::write(&huge_file, b"huge-bytes").unwrap();
    core.record_cached_attachment(&AttachmentCacheWrite {
        host_id: key.host_id.clone(),
        session_id: key.session_id.clone(),
        cache_key: huge_key,
        ext: "png".into(),
        media_type: "image/png".into(),
        bytes: crate::cache::ATTACHMENT_CACHE_BYTES + 1,
        sha256: "c".repeat(64),
    })
    .unwrap();
    let after_huge = core.cached_attachments().unwrap();
    for record in &after_huge {
        assert!(
            std::path::Path::new(&record.local_path).is_file(),
            "cached_attachments returned record with deleted file: {}",
            record.local_path
        );
    }
}

#[tokio::test]
async fn bug54_shared_cache_key_deletion_preserves_file_for_sibling_sessions() {
    use crate::api::AttachmentCacheWrite;
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let attachment_dir = dir.path().join("caches").join("attachments");
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let core = core.configure_attachment_cache_dir(Some(attachment_dir.clone()));
    let s1 = core.session_key("session-1").await.unwrap();
    let s2 = core.session_key("session-2").await.unwrap();

    let shared_key = "4".repeat(64);
    let shared_file = attachment_dir.join(format!("{shared_key}.png"));
    std::fs::write(&shared_file, b"shared-verified-bytes").unwrap();
    for session in [&s1, &s2] {
        core.record_cached_attachment(&AttachmentCacheWrite {
            host_id: session.host_id.clone(),
            session_id: session.session_id.clone(),
            cache_key: shared_key.clone(),
            ext: "png".into(),
            media_type: "image/png".into(),
            bytes: 21,
            sha256: "d".repeat(64),
        })
        .unwrap();
    }

    // Forgetting s1 must NOT delete the physical file still referenced by s2.
    core.forget_cached_attachment(&s1, &shared_key).unwrap();
    assert!(
        shared_file.exists(),
        "forgetting s1 must not delete the shared cached file still referenced by s2"
    );
    let remaining = core.cached_attachments().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].session_id, s2.session_id);

    // Forgetting s2 drops the final reference, so now the file must be deleted.
    core.forget_cached_attachment(&s2, &shared_key).unwrap();
    assert!(
        !shared_file.exists(),
        "forgetting the last referencing session must delete the file"
    );

    // Same-class check: LRU eviction and host-clear must also keep the physical
    // file while another host/session row still references the same cache_key.
    let shared_host_key = "5".repeat(64);
    let shared_host_file = attachment_dir.join(format!("{shared_host_key}.png"));
    std::fs::write(&shared_host_file, b"cross-host-bytes").unwrap();
    let cache = core.cache().unwrap();
    cache
        .put_attachment_cache(&crate::cache::AttachmentCacheRecord {
            host_id: s1.host_id.clone(),
            session_id: s1.session_id.clone(),
            cache_key: shared_host_key.clone(),
            ext: "png".into(),
            media_type: "image/png".into(),
            bytes: crate::cache::ATTACHMENT_CACHE_BYTES / 2 + 10,
            sha256: "e".repeat(64),
            created_at_unix_ms: 100,
            last_accessed_unix_ms: 100,
        })
        .unwrap();
    cache
        .put_attachment_cache(&crate::cache::AttachmentCacheRecord {
            host_id: "other-host".to_owned(),
            session_id: "other-session".to_owned(),
            cache_key: shared_host_key.clone(),
            ext: "png".into(),
            media_type: "image/png".into(),
            bytes: crate::cache::ATTACHMENT_CACHE_BYTES / 2 + 10,
            sha256: "e".repeat(64),
            created_at_unix_ms: 200,
            last_accessed_unix_ms: 200,
        })
        .unwrap();
    // Over-budget hydration evicts the older row (s1), but other-host still
    // references shared_host_key so the file must stay on disk.
    let live = core.cached_attachments().unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].host_id, "other-host");
    assert!(
        shared_host_file.exists(),
        "LRU eviction must not delete a file still referenced by another row"
    );

    // Add a second row for s1 again and clear only s1's host: other-host keeps the file.
    cache
        .put_attachment_cache(&crate::cache::AttachmentCacheRecord {
            host_id: s1.host_id.clone(),
            session_id: s1.session_id.clone(),
            cache_key: shared_host_key.clone(),
            ext: "png".into(),
            media_type: "image/png".into(),
            bytes: 16,
            sha256: "e".repeat(64),
            created_at_unix_ms: 300,
            last_accessed_unix_ms: 300,
        })
        .unwrap();
    core.clear_cached_attachments_for_hosts(std::slice::from_ref(&s1.host_id))
        .unwrap();
    assert!(
        shared_host_file.exists(),
        "clearing one host must not delete a shared file still referenced by another host"
    );
    core.clear_cached_attachments_for_hosts(&["other-host".to_owned()])
        .unwrap();
    assert!(
        !shared_host_file.exists(),
        "clearing the final host referencing the key must delete the file"
    );
}
