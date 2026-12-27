use super::*;
use crate::api::test_support::{history_message, FakeAccess};
use crate::api::{ClientConfig, ClientService, Core, MemorySecretStore, PairingDecision};
use std::sync::Arc;

async fn paired() -> (tempfile::TempDir, Core, FakeAccess) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("client.toml");
    Core::write_config(
        &path,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let core = Core::open(&path, secrets).unwrap();
    let access = FakeAccess::start().await;
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    (directory, core, access)
}

fn key(_core: &Core) -> SessionKey {
    SessionKey::new("host-1", "session-1").unwrap()
}

#[test]
fn reverse_page_must_attest_the_watch_projection_and_cut() {
    let page = whalerein_proto::HistoryPage {
        projection_id: "view".into(),
        cut_cursor: "watch-head".into(),
        batch: Some(whalerein_proto::HistoryBatch {
            to_cursor: "watch-head".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(Core::validate_watch_cut(&page, "view", "watch-head").is_ok());
    for (view, cut) in [
        ("view", ""),
        ("view", "reverse-cut"),
        ("moved", "watch-head"),
    ] {
        assert_eq!(
            Core::validate_watch_cut(&page, view, cut)
                .unwrap_err()
                .code(),
            "snapshot_required"
        );
    }
    let mut invalid = page;
    invalid.batch.as_mut().unwrap().to_cursor = "other-head".into();
    assert_eq!(
        Core::validate_watch_cut(&invalid, "view", "watch-head")
            .unwrap_err()
            .code(),
        "snapshot_required"
    );
}

#[tokio::test]
async fn watch_cut_uses_the_inline_reply_budget() {
    let (_directory, core, access) = paired().await;
    let (projection, cut) = {
        let mut host = access.host.lock().unwrap();
        host.history_messages = vec![history_message("large", &"w".repeat(80_000))];
        (host.history_projection.clone(), host.history_cut.clone())
    };
    let request = HistoryPageRequest::new(key(&core));
    let (page, _) = core
        .history_page_at(&request, &projection, &cut)
        .await
        .unwrap();
    assert_eq!(page.messages.len(), 1);
    let budget = access.host.lock().unwrap().history_request_bytes[0];
    assert!(
        budget < 512 * 1024,
        "watch fallback fits one WebSocket frame: {budget}"
    );
    assert!(budget >= 1024);
}

#[tokio::test]
async fn older_history_page_uses_the_inline_reply_budget() {
    let (_directory, core, access) = paired().await;
    {
        let mut host = access.host.lock().unwrap();
        host.history_messages = vec![
            history_message("older", "one"),
            history_message("recent", "two"),
        ];
    }
    let mut first_req = HistoryPageRequest::new(key(&core));
    first_req.max_messages = 1;
    let first = core.history_page(&first_req).await.unwrap();
    let continuation = first.continuation.expect("older continuation");

    let next_req = HistoryPageRequest::new(key(&core)).continuation(continuation);
    let older = core.history_page(&next_req).await.unwrap();
    assert_eq!(older.messages.len(), 1);
    let budgets = access.host.lock().unwrap().history_request_bytes.clone();
    assert_eq!(budgets.len(), 2);
    for budget in budgets {
        assert!(
            budget < 512 * 1024,
            "every online history page fits one WebSocket frame: {budget}"
        );
        assert!(budget >= 1024);
    }
}

#[tokio::test]
async fn explicit_cache_history_reads_a_watch_window_without_an_older_continuation() {
    let (_directory, core, access) = paired().await;
    let (projection, cut) = {
        let mut host = access.host.lock().unwrap();
        host.history_messages = vec![
            history_message("older", "one"),
            history_message("recent", "two"),
        ];
        (host.history_projection.clone(), host.history_cut.clone())
    };
    let mut request = HistoryPageRequest::new(key(&core));
    request.max_messages = 1;
    let (_, recent) = core
        .history_page_at(&request, &projection, &cut)
        .await
        .unwrap();
    assert!(!recent.complete);
    core.cache()
        .unwrap()
        .store_recent_history(&request.session, &recent)
        .unwrap();
    let page = core.history_page(&request.cache()).await.unwrap();
    assert_eq!(page.source, HistorySource::Cache);
    assert_eq!(page.projection, projection);
    assert!(!page.complete && page.continuation.is_none());
    assert_eq!(page.messages[0].message_id, "recent");
}

#[tokio::test]
async fn latest_first_pages_walk_older_history_without_gaps_and_stay_chronological() {
    let (_directory, core, access) = paired().await;
    {
        let mut host = access.host.lock().unwrap();
        host.history_messages = vec![
            history_message("m1", "one"),
            history_message("m2", "two"),
            history_message("m3", "three"),
            history_message("m4", "four"),
            history_message("m5", "five"),
        ];
        host.history_page_size = 2;
    }
    let session = key(&core);
    let mut request = HistoryPageRequest::new(session.clone());
    request.max_messages = 2;
    let first = core.history_page(&request).await.unwrap();
    assert_eq!(first.source, HistorySource::Online);
    assert_eq!(first.projection, "projection-1");
    assert!(!first.complete);
    assert_eq!(
        first
            .messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>(),
        ["m4", "m5"]
    );
    assert!(first.continuation.is_some());
    let second = core
        .history_page(
            &request
                .clone()
                .continuation(first.continuation.clone().unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(
        second
            .messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>(),
        ["m2", "m3"]
    );
    assert!(!second.complete);
    let third = core
        .history_page(
            &request
                .clone()
                .continuation(second.continuation.clone().unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(
        third
            .messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>(),
        ["m1"]
    );
    assert!(third.complete);
    assert!(third.continuation.is_none());
    assert_eq!(access.host.lock().unwrap().history_reads, 3);
    assert!(!core.data_dir().join("watch.lock").exists());
}

#[tokio::test]
async fn exact_read_resolves_the_same_canonical_message_as_a_page() {
    let (_directory, core, access) = paired().await;
    access.host.lock().unwrap().history_messages =
        vec![history_message("m1", "one"), history_message("m2", "two")];
    let session = key(&core);
    let page = core
        .history_page(&HistoryPageRequest::new(session.clone()))
        .await
        .unwrap();
    let reference =
        MessageReference::new(session, "m2", "locator:m2", page.projection.clone()).unwrap();
    let message = core.history_message(&reference).await.unwrap();
    assert_eq!(message.message_id, "m2");
    assert_eq!(
        crate::conversation::message_text(&message),
        crate::conversation::message_text(&page.messages[1])
    );
    // The token form is the only form consumers persist.
    let token = reference.to_token();
    let parsed: MessageReference = token.parse().unwrap();
    assert_eq!(parsed.message_id(), "m2");
    assert_eq!(parsed, reference);
}

#[tokio::test]
async fn wrong_scope_tampered_and_replayed_continuations_fail_closed() {
    let (_directory, core, access) = paired().await;
    {
        let mut host = access.host.lock().unwrap();
        host.history_messages = vec![
            history_message("m1", "one"),
            history_message("m2", "two"),
            history_message("m3", "three"),
        ];
        host.history_page_size = 1;
    }
    let session = key(&core);
    let mut request = HistoryPageRequest::new(session.clone());
    request.max_messages = 1;
    let first = core.history_page(&request).await.unwrap();
    let token = first.continuation.unwrap();

    let mut tampered = token.to_string();
    let last = tampered.pop().unwrap();
    tampered.push(if last == 'a' { 'b' } else { 'a' });
    let tampered = tampered.parse::<HistoryContinuation>().unwrap();
    let error = core
        .history_page(&request.clone().continuation(tampered))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "snapshot_required");

    let other = SessionKey::new("host-1", "session-2").unwrap();
    let mut other_request = HistoryPageRequest::new(other);
    other_request.max_messages = 1;
    let error = core
        .history_page(&other_request.continuation(token.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "snapshot_required");

    // A projection change cannot walk the continuation forward.
    access.host.lock().unwrap().history_projection = "projection-2".into();
    let error = core
        .history_page(&request.clone().continuation(token))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "snapshot_required");
}

#[tokio::test]
async fn malformed_continuation_payloads_fail_closed_at_each_branch() {
    let (_directory, core, _access) = paired().await;
    let session = key(&core);
    let base = ContinuationPayload {
        v: 1,
        host: session.host_id.clone(),
        session: session.session_id.clone(),
        projection: "projection-1".into(),
        cut: "cut".into(),
        next: "next".into(),
        source: "online".into(),
        generation: 1,
        install: "install".into(),
        issued_at_unix_ms: crate::util::now_unix_ms(),
    };
    let token = |payload: &ContinuationPayload| HistoryContinuation {
        token: encode_token(CONTINUATION_DOMAIN, payload),
    };
    assert!(core
        .continuation_from_token(&token(&base), &session, HistoryMode::Source)
        .is_ok());

    let mut expired = base.clone();
    expired.issued_at_unix_ms = 0;
    assert!(core
        .continuation_from_token(&token(&expired), &session, HistoryMode::Source)
        .is_err());

    let mut wrong_scope = base.clone();
    wrong_scope.host = "host-other".into();
    assert!(core
        .continuation_from_token(&token(&wrong_scope), &session, HistoryMode::Source)
        .is_err());

    let mut wrong_version = base.clone();
    wrong_version.v = 2;
    assert!(core
        .continuation_from_token(&token(&wrong_version), &session, HistoryMode::Source)
        .is_err());

    let mut bad_source = base.clone();
    bad_source.source = "bogus".into();
    assert!(core
        .continuation_from_token(&token(&bad_source), &session, HistoryMode::Source)
        .is_err());

    let mut mismatched = base.clone();
    mismatched.source = "cache".into();
    assert!(core
        .continuation_from_token(&token(&mismatched), &session, HistoryMode::Source)
        .is_err());

    for broken in [
        {
            let mut value = base.clone();
            value.projection.clear();
            value
        },
        {
            let mut value = base.clone();
            value.cut.clear();
            value
        },
        {
            let mut value = base.clone();
            value.next.clear();
            value
        },
    ] {
        assert!(core
            .continuation_from_token(&token(&broken), &session, HistoryMode::Source)
            .is_err());
    }
}

#[tokio::test]
async fn exact_read_of_a_missing_or_stale_reference_is_an_explicit_failure() {
    let (_directory, core, access) = paired().await;
    access.host.lock().unwrap().history_messages.clear();
    let reference =
        MessageReference::new(key(&core), "missing", "locator:missing", "projection-1").unwrap();
    let error = core.history_message(&reference).await.unwrap_err();
    assert_eq!(error.code(), "not_found");
    access.host.lock().unwrap().history_messages = vec![history_message("message-1", "x")];
    let stale = MessageReference::new(
        key(&core),
        "message-1",
        "locator:message-1",
        "projection-old",
    )
    .unwrap();
    let error = core.history_message(&stale).await.unwrap_err();
    assert_eq!(error.code(), "snapshot_required");
}

#[tokio::test]
async fn history_diagnostics_are_stable_redacted_stages() {
    use crate::diagnostics::journal::CapturingSink;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("client.toml");
    Core::write_config(
        &path,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let sink = Arc::new(CapturingSink::default());
    let core =
        Core::open_with_diagnostic_sink(&path, Arc::new(MemorySecretStore::new()), sink.clone())
            .unwrap();
    let access = FakeAccess::start().await;
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.history_messages = vec![
            history_message("m1", "HISTORY-BODY-MARKER"),
            history_message("m2", "second"),
            history_message("m3", "third"),
        ];
        host.history_page_size = 1;
    }
    let mut request = HistoryPageRequest::new(key(&core));
    request.max_messages = 1;
    let page = core.history_page(&request).await.unwrap();
    let token = page.continuation.unwrap();
    let mut tampered = token.to_string();
    let last = tampered.pop().unwrap();
    tampered.push(if last == 'a' { 'b' } else { 'a' });
    let error = core
        .history_page(&request.continuation(tampered.parse::<HistoryContinuation>().unwrap()))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "snapshot_required");
    let events = sink
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|event| event.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(events.contains("history_page"));
    assert!(events.contains("history_continuation"));
    assert!(events.contains("invalid_continuation"));
    assert!(events.contains("snapshot_required"));
    assert!(!events.contains("HISTORY-BODY-MARKER"));
    assert!(!events.contains("whr1."));
    assert!(!events.contains("page:"));
    assert!(!events.contains("session-1"));
}

/// Isolated test-only comparator (task 6.5): the same seeded history is
/// read with the pre-change broad page target and with the epoch-5 fitted
/// first page under the same transport profile and connection. It records
/// the first-page Host request bytes and initially visible records, and
/// proves full traversal identity.
#[tokio::test]
async fn first_history_comparison_records_the_packing_tradeoff() {
    use crate::api::test_support::history_message;
    let cases = [
        (
            "small",
            vec![
                history_message("s1", "one"),
                history_message("s2", "two"),
                history_message("s3", "three"),
            ],
        ),
        ("mixed", {
            let mut messages = Vec::new();
            for index in 0..6 {
                messages.push(history_message(&format!("m{index}"), "mixed small record"));
            }
            messages.push(history_message("big", &"y".repeat(12 * 1024)));
            for index in 7..12 {
                messages.push(history_message(&format!("m{index}"), "mixed small record"));
            }
            messages
        }),
        ("large-leading", {
            let mut messages = vec![history_message("large", &"z".repeat(48 * 1024))];
            for index in 1..5 {
                messages.push(history_message(&format!("n{index}"), "tail record"));
            }
            messages
        }),
    ];
    let mut summary = Vec::new();
    for (name, messages) in cases {
        let (_directory, core, access) = paired().await;
        access.host.lock().unwrap().history_messages = messages;
        let session = key(&core);
        set_broad_first_page(true);
        let broad = core
            .history_page(&HistoryPageRequest::new(session.clone()))
            .await
            .unwrap();
        set_broad_first_page(false);
        let broad_ids: Vec<String> = broad
            .messages
            .iter()
            .map(|m| m.message_id.clone())
            .collect();
        let fitted = core
            .history_page(&HistoryPageRequest::new(session.clone()))
            .await
            .unwrap();
        let fitted_ids: Vec<String> = fitted
            .messages
            .iter()
            .map(|m| m.message_id.clone())
            .collect();
        assert!(
            broad_ids.ends_with(&fitted_ids),
            "{name}: a fitted page is the newest suffix of the broad page"
        );
        let mut all = Vec::new();
        let mut request = HistoryPageRequest::new(session.clone());
        loop {
            let page = core.history_page(&request).await.unwrap();
            all.extend(page.messages.iter().map(|m| m.message_id.clone()));
            match page.continuation {
                Some(continuation) => {
                    request = HistoryPageRequest::new(session.clone());
                    request.continuation = Some(continuation);
                }
                None => break,
            }
        }
        assert_eq!(
            all, broad_ids,
            "{name}: full traversal keeps every record once"
        );
        let reads = access.host.lock().unwrap().history_request_bytes.clone();
        summary.push(format!(
            "{{\"case\":\"{name}\",\"records\":{},\"broad_records\":{},\"broad_request_bytes\":{},\"fitted_records\":{},\"fitted_request_bytes\":{}}}",
            all.len(),
            broad_ids.len(),
            reads.first().copied().unwrap_or(0),
            fitted_ids.len(),
            reads.get(1).copied().unwrap_or(0),
        ));
    }
    println!("FIRST_HISTORY_COMPARISON {}", summary.join(","));
}

#[tokio::test]
async fn first_visible_page_fits_the_inline_reply_budget_and_continuations_keep_the_caller_bound() {
    let (_directory, core, access) = paired().await;
    access.host.lock().unwrap().history_messages =
        vec![history_message("m1", "one"), history_message("m2", "two")];
    let session = key(&core);
    let mut first = HistoryPageRequest::new(session.clone());
    first.max_messages = 1;
    first.max_bytes = 512 * 1024;
    let page = core.history_page(&first).await.unwrap();
    let reads = access.host.lock().unwrap().history_request_bytes.clone();
    assert_eq!(reads.len(), 1);
    assert!(
        reads[0] < 512 * 1024,
        "first page is fitted to the WebSocket reply budget: {}",
        reads[0]
    );
    assert!(reads[0] >= 1024);
    let continuation = page
        .continuation
        .expect("two messages with max one per page");
    let mut next = HistoryPageRequest::new(session);
    next.continuation = Some(continuation);
    next.max_bytes = 12_345;
    core.history_page(&next).await.unwrap();
    let reads = access.host.lock().unwrap().history_request_bytes.clone();
    assert_eq!(
        reads.last().copied(),
        Some(12_345),
        "a continuation keeps the caller bound"
    );
}

#[tokio::test]
async fn page_budgets_change_packing_not_canonical_content_or_identity() {
    let (_directory, core, access) = paired().await;
    access.host.lock().unwrap().history_messages = vec![
        history_message("m1", "one"),
        history_message("m2", "two"),
        history_message("m3", "three"),
    ];
    let session = key(&core);
    let mut narrow = HistoryPageRequest::new(session.clone());
    narrow.max_messages = 1;
    narrow.max_bytes = 16;
    let narrow = core.history_page(&narrow).await.unwrap();
    assert_eq!(narrow.messages.len(), 1);
    let mut wide = HistoryPageRequest::new(session.clone());
    wide.max_messages = 3;
    wide.max_bytes = 256 * 1024;
    let wide = core.history_page(&wide).await.unwrap();
    assert_eq!(wide.messages.len(), 3);
    assert_eq!(narrow.projection, wide.projection);
    assert_eq!(
        narrow.messages[0].message_id,
        wide.messages.last().unwrap().message_id
    );
    assert_eq!(narrow.messages[0], *wide.messages.last().unwrap());
    let reference = MessageReference::from_committed(
        &session,
        &whalerein_proto::CommittedMessageRef {
            session: Some((&session).into()),
            message_id: narrow.messages[0].message_id.clone(),
            source_locator: "locator".into(),
            projection_id: narrow.projection.clone(),
        },
    )
    .unwrap();
    let exact = core.history_message(&reference).await.unwrap();
    assert_eq!(exact, narrow.messages[0]);
}

#[tokio::test]
async fn an_oversized_cached_message_fails_before_the_cut_advances() {
    let (_directory, core, _access) = paired().await;
    let session = key(&core);
    let cache = core.cache().unwrap();
    cache
        .apply_history_page(&whalerein_proto::HistoryPage {
            session: Some((&session).into()),
            batch: Some(whalerein_proto::HistoryBatch {
                from_cursor: "start".into(),
                to_cursor: "cut".into(),
                batch_id: "batch".into(),
                projection_id: "cache".into(),
                changes: vec![whalerein_proto::MessageUpsert {
                    message: Some(history_message("large", &"x".repeat(4096))),
                    origin: None,
                }],
            }),
            cut_cursor: "cut".into(),
            complete: true,
            snapshot: true,
            continuation: String::new(),
            projection_id: "cache".into(),
            source: HistorySource::Cache.as_wire(),
        })
        .unwrap();
    let mut request = HistoryPageRequest::new(session.clone()).cache();
    request.max_bytes = 1;
    let error = core.history_page(&request).await.unwrap_err();
    assert_eq!(error.code(), "payload_too_large");
    // The failed attempt does not advance a cut or invalidate the view. A
    // later page with enough capacity returns the same canonical message.
    let cache = core.cache().unwrap();
    assert_eq!(
        cache.history_view(&session).unwrap().unwrap().projection,
        "cache"
    );
    let mut retry = request.clone();
    retry.max_bytes = 8 * 1024;
    let page = core.history_page(&retry).await.unwrap();
    assert_eq!(page.messages[0].message_id, "large");
    assert_eq!(
        page.messages[0],
        ConversationMessage::from(history_message("large", &"x".repeat(4096)))
    );
    assert_eq!(
        cache.history_view(&session).unwrap().unwrap().projection,
        "cache"
    );
}

#[tokio::test]
async fn live_commit_and_cached_page_carry_identical_canonical_content() {
    let (_directory, core, _access) = paired().await;
    let session = key(&core);
    let cache = core.cache().unwrap();
    cache
        .apply_history_page(&whalerein_proto::HistoryPage {
            session: Some((&session).into()),
            batch: Some(whalerein_proto::HistoryBatch {
                from_cursor: "start".into(),
                to_cursor: "cut-1".into(),
                batch_id: "snapshot".into(),
                projection_id: "projection-1".into(),
                changes: vec![whalerein_proto::MessageUpsert {
                    message: Some(history_message("m1", "one")),
                    origin: None,
                }],
            }),
            cut_cursor: "cut-1".into(),
            complete: true,
            snapshot: true,
            continuation: String::new(),
            projection_id: "projection-1".into(),
            source: HistorySource::Cache.as_wire(),
        })
        .unwrap();
    let upsert = whalerein_proto::MessageUpsert {
        message: Some(history_message("m2", "two")),
        origin: None,
    };
    let mut conversation = crate::conversation::Conversation::default();
    let live = conversation.committed(&upsert).unwrap();
    let crate::conversation::ViewUpdate::Message {
        message: live_message,
        ..
    } = live
    else {
        panic!("expected a committed live Message")
    };
    cache
        .apply_history_page(&whalerein_proto::HistoryPage {
            session: Some((&session).into()),
            batch: Some(whalerein_proto::HistoryBatch {
                from_cursor: "cut-1".into(),
                to_cursor: "cut-2".into(),
                batch_id: "live".into(),
                projection_id: "projection-1".into(),
                changes: vec![upsert],
            }),
            cut_cursor: "cut-2".into(),
            complete: true,
            snapshot: false,
            continuation: String::new(),
            projection_id: "projection-1".into(),
            source: HistorySource::Cache.as_wire(),
        })
        .unwrap();
    let mut request = HistoryPageRequest::new(session).cache();
    request.max_messages = 10;
    let page = core.history_page(&request).await.unwrap();
    assert_eq!(page.projection, "projection-1");
    assert_eq!(page.messages[1], live_message);
}

#[tokio::test]
async fn no_install_returns_a_finite_empty_cache_page_without_touching_the_host() {
    let (_directory, core, access) = paired().await;
    let before = access.host.lock().unwrap().history_reads;
    let request = HistoryPageRequest::new(key(&core)).cache();
    let page = core.history_page(&request).await.unwrap();
    assert_eq!(page.source, HistorySource::Cache);
    assert!(page.complete);
    assert!(page.messages.is_empty());
    assert!(page.activities.is_empty());
    assert!(page.continuation.is_none());
    assert_eq!(access.host.lock().unwrap().history_reads, before);
    assert!(page.projection.is_empty());
}

#[tokio::test]
async fn an_obsolete_cached_projection_is_fenced_explicitly() {
    let (_directory, core, _access) = paired().await;
    let session = key(&core);
    let cache = core.cache().unwrap();
    cache
        .apply_history_page(&whalerein_proto::HistoryPage {
            session: Some((&session).into()),
            batch: Some(whalerein_proto::HistoryBatch {
                from_cursor: "start".into(),
                to_cursor: "cut".into(),
                batch_id: "old".into(),
                projection_id: "projection-old".into(),
                changes: vec![whalerein_proto::MessageUpsert {
                    message: Some(history_message("old", "obsolete")),
                    origin: None,
                }],
            }),
            cut_cursor: "cut".into(),
            complete: true,
            snapshot: true,
            continuation: String::new(),
            projection_id: "projection-old".into(),
            source: HistorySource::Cache.as_wire(),
        })
        .unwrap();
    // Simulate a version-2 row migrated with no projection identity.
    cache.clear_projection_for_test(&session).unwrap();
    let error = core
        .history_page(&HistoryPageRequest::new(session).cache())
        .await
        .unwrap_err();
    assert_eq!(error.code(), "snapshot_required");
}

#[tokio::test]
async fn cache_pages_are_local_do_not_touch_the_host_and_are_fenced_on_replacement() {
    let (_directory, core, access) = paired().await;
    let session = key(&core);
    let cache = core.cache().unwrap();
    cache
        .apply_history_page(&whalerein_proto::HistoryPage {
            session: Some((&session).into()),
            batch: Some(whalerein_proto::HistoryBatch {
                from_cursor: "start".into(),
                to_cursor: "cut".into(),
                batch_id: "batch".into(),
                projection_id: "cache".into(),
                changes: vec![
                    whalerein_proto::MessageUpsert {
                        message: Some(history_message("m1", "one")),
                        origin: None,
                    },
                    whalerein_proto::MessageUpsert {
                        message: Some(history_message("m2", "two")),
                        origin: None,
                    },
                    whalerein_proto::MessageUpsert {
                        message: Some(history_message("m3", "three")),
                        origin: None,
                    },
                ],
            }),
            cut_cursor: "cut".into(),
            complete: true,
            snapshot: true,
            continuation: String::new(),
            projection_id: "cache".into(),
            source: HistorySource::Cache.as_wire(),
        })
        .unwrap();
    let before = access.host.lock().unwrap().history_reads;
    let mut request = HistoryPageRequest::new(session.clone()).cache();
    request.max_messages = 2;
    let page = core.history_page(&request).await.unwrap();
    assert_eq!(page.source, HistorySource::Cache);
    assert_eq!(
        page.messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>(),
        ["m2", "m3"]
    );
    assert_eq!(access.host.lock().unwrap().history_reads, before);
    let continuation = page.continuation.unwrap();
    let older = core
        .history_page(&request.clone().continuation(continuation.clone()))
        .await
        .unwrap();
    assert_eq!(older.messages.len(), 1);
    assert!(older.complete);

    // Replacement invalidates the previous local cut.
    cache
        .apply_history_page(&whalerein_proto::HistoryPage {
            session: Some((&session).into()),
            batch: Some(whalerein_proto::HistoryBatch {
                from_cursor: "start".into(),
                to_cursor: "new".into(),
                batch_id: "replacement".into(),
                projection_id: "cache".into(),
                changes: vec![whalerein_proto::MessageUpsert {
                    message: Some(history_message("replacement", "new")),
                    origin: None,
                }],
            }),
            cut_cursor: "new".into(),
            complete: true,
            snapshot: true,
            continuation: String::new(),
            projection_id: "cache".into(),
            source: HistorySource::Cache.as_wire(),
        })
        .unwrap();
    let error = core
        .history_page(&request.clone().continuation(continuation.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "snapshot_required");

    // Eviction/clear also invalidates the install. The empty page is only
    // for a session that never had a cache installation.
    cache.clear().unwrap();
    let error = core
        .history_page(&request.clone().continuation(continuation))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "snapshot_required");
}

#[tokio::test]
#[allow(clippy::type_complexity)]
async fn normalized_pages_reject_scope_source_and_continuation_mismatches() {
    let (_directory, core, _access) = paired().await;
    let session = key(&core);
    let valid_page = || whalerein_proto::HistoryPage {
        session: Some(whalerein_proto::SessionKey {
            host_id: "host-1".into(),
            session_id: "session-1".into(),
        }),
        source: whalerein_proto::HistorySource::Online as i32,
        projection_id: "projection".into(),
        cut_cursor: "cut".into(),
        complete: true,
        batch: Some(whalerein_proto::HistoryBatch {
            from_cursor: "older".into(),
            to_cursor: "cut".into(),
            batch_id: "batch".into(),
            projection_id: "projection".into(),
            changes: vec![whalerein_proto::MessageUpsert {
                message: Some(history_message("message-1", "fixture")),
                ..Default::default()
            }],
        }),
        ..Default::default()
    };
    let page = core
        .normalize_page(&session, &valid_page(), None, 10)
        .unwrap();
    assert_eq!(page.projection, "projection");
    assert_eq!(page.messages.len(), 1);
    assert!(page.complete);
    assert!(page.continuation.is_none());

    let cases: Vec<(&str, Box<dyn Fn(&mut whalerein_proto::HistoryPage)>)> = vec![
        (
            "security_error",
            Box::new(|p| {
                p.session.as_mut().unwrap().host_id = "host-2".into();
            }),
        ),
        ("security_error", Box::new(|p| p.source = 0)),
        (
            "security_error",
            Box::new(|p| {
                p.source = whalerein_proto::HistorySource::Cache as i32;
            }),
        ),
        ("snapshot_required", Box::new(|p| p.projection_id.clear())),
        (
            "snapshot_required",
            Box::new(|p| p.projection_id = "x".repeat(129)),
        ),
        ("security_error", Box::new(|p| p.batch = None)),
        (
            "snapshot_required",
            Box::new(|p| {
                p.batch.as_mut().unwrap().projection_id = "other".into();
            }),
        ),
        ("security_error", Box::new(|p| p.cut_cursor.clear())),
        (
            "security_error",
            Box::new(|p| p.cut_cursor = "x".repeat(4097)),
        ),
    ];
    for (expected, mutate) in cases {
        let mut page = valid_page();
        mutate(&mut page);
        let error = core.normalize_page(&session, &page, None, 10).unwrap_err();
        assert_eq!(error.code(), expected, "{error}");
    }
    assert!(core
        .normalize_page(&session, &valid_page(), None, 0)
        .unwrap_err()
        .to_string()
        .contains("exceeded its bound"));

    let mut open = valid_page();
    open.complete = false;
    assert!(core
        .normalize_page(&session, &open, None, 10)
        .unwrap()
        .continuation
        .is_some());
    let binding = || ContinuationBinding {
        projection: "projection".into(),
        cut: "cut".into(),
        next: "older".into(),
        source: HistorySource::Online,
        generation: 0,
        install: String::new(),
    };
    let mut cached_binding = binding();
    cached_binding.source = HistorySource::Cache;
    assert_eq!(
        core.normalize_page(&session, &open, Some(cached_binding), 10)
            .unwrap_err()
            .code(),
        "snapshot_required"
    );
    let mut changed_projection = binding();
    changed_projection.projection = "other".into();
    assert_eq!(
        core.normalize_page(&session, &open, Some(changed_projection), 10)
            .unwrap_err()
            .code(),
        "snapshot_required"
    );
    let mut changed_cut = binding();
    changed_cut.cut = "other".into();
    assert_eq!(
        core.normalize_page(&session, &open, Some(changed_cut), 10)
            .unwrap_err()
            .code(),
        "snapshot_required"
    );
    let no_progress = binding();
    assert_eq!(
        core.normalize_page(&session, &open, Some(no_progress), 10)
            .unwrap_err()
            .code(),
        "snapshot_required"
    );
}

#[tokio::test]
async fn exact_message_read_honors_the_hosts_inline_byte_budget_consistently_with_paged_reads() {
    use crate::access::transport::TransportBudget;

    let (_directory, core, access) = paired().await;
    access.host.lock().unwrap().history_messages = vec![history_message("m1", "body")];
    let session = key(&core);

    let mut page_request = HistoryPageRequest::new(session.clone());
    page_request.max_bytes = MAX_PAGE_BYTES;
    let page = core.history_page(&page_request).await.unwrap();
    let reference = MessageReference::from_committed(
        &session,
        &whalerein_proto::CommittedMessageRef {
            session: Some((&session).into()),
            message_id: "m1".into(),
            source_locator: "locator".into(),
            projection_id: page.projection.clone(),
        },
    )
    .unwrap();
    let message = core.history_message(&reference).await.unwrap();
    assert_eq!(message.message_id, "m1");

    let expected_default = core.inline_history_byte_budget(&session.host_id);
    assert!(
        expected_default > DEFAULT_MAX_BYTES,
        "default transport inline budget should exceed 256 KiB: {expected_default}"
    );
    let reads = access.host.lock().unwrap().history_request_bytes.clone();
    assert_eq!(
        reads,
        vec![expected_default, expected_default],
        "exact read must request the same inline byte budget as a paged read"
    );

    // When the Host advertises a smaller receive packet budget, both paged and
    // exact reads must honor that smaller inline budget instead of 256 KiB.
    let smaller = TransportBudget {
        packet_bytes: 48 * 1024,
        ..Default::default()
    };
    core.runtime
        .set_channel_receive(&session.host_id, smaller, 3);
    access.host.lock().unwrap().history_request_bytes.clear();
    let _ = core.history_page(&page_request).await.unwrap();
    let _ = core.history_message(&reference).await.unwrap();

    let expected_small = core.inline_history_byte_budget(&session.host_id);
    assert!(
        expected_small < 48 * 1024,
        "host-advertised smaller budget must bound inline reads: {expected_small}"
    );
    let reads = access.host.lock().unwrap().history_request_bytes.clone();
    assert_eq!(
        reads,
        vec![expected_small, expected_small],
        "exact read must honor the host's smaller inline byte budget"
    );
}

#[tokio::test]
async fn an_unknown_history_source_is_a_protocol_version_error() {
    let (_directory, core, access) = paired().await;
    {
        let mut host = access.host.lock().unwrap();
        host.history_messages = vec![history_message("m1", "one")];
        // A newer Host adds a source value this build does not know.
        host.history_source = Some(99);
    }
    let session = key(&core);
    let paged = core
        .history_page(&HistoryPageRequest::new(session.clone()))
        .await
        .unwrap_err();
    assert_eq!(paged.code(), "protocol_version_incompatible", "{paged}");
    assert_eq!(paged.exit_code(), 9);
    assert_eq!(paged.action(), "upgrade");

    let reference =
        MessageReference::new(session.clone(), "m1", "locator:m1", "projection-1").unwrap();
    let exact = core.history_message(&reference).await.unwrap_err();
    assert_eq!(exact.code(), "protocol_version_incompatible", "{exact}");
    assert_eq!(exact.exit_code(), 9);
    assert_eq!(exact.action(), "upgrade");

    // A known non-online source on an online read is an invalid payload, not a
    // version mismatch, and keeps its scope/config error classification.
    for source in [
        whalerein_proto::HistorySource::Unspecified as i32,
        whalerein_proto::HistorySource::Cache as i32,
    ] {
        access.host.lock().unwrap().history_source = Some(source);
        let error = core
            .history_page(&HistoryPageRequest::new(session.clone()))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "security_error", "source {source}: {error}");
        let error = core.history_message(&reference).await.unwrap_err();
        assert_eq!(error.code(), "security_error", "source {source}: {error}");
    }
}

#[tokio::test]
async fn an_unexpected_history_response_payload_is_a_protocol_version_error() {
    let (_directory, core, access) = paired().await;
    access.host.lock().unwrap().wrong_payload = true;
    let session = key(&core);
    let paged = core
        .history_page(&HistoryPageRequest::new(session.clone()))
        .await
        .unwrap_err();
    assert_eq!(paged.code(), "protocol_version_incompatible", "{paged}");
    assert_eq!(paged.exit_code(), 9);
    assert_eq!(paged.action(), "upgrade");

    let reference =
        MessageReference::new(session, "message-1", "locator:message-1", "projection-1").unwrap();
    let exact = core.history_message(&reference).await.unwrap_err();
    assert_eq!(exact.code(), "protocol_version_incompatible", "{exact}");
    assert_eq!(exact.exit_code(), 9);
    assert_eq!(exact.action(), "upgrade");
}

/// A reference Core accepted within the WIRE field bounds must survive the
/// token round trip consumers use to persist and pass it back (`--message`).
#[test]
fn message_reference_tokens_round_trip_at_wire_field_bounds() {
    let session = SessionKey::new("h".repeat(200), "s".repeat(512)).unwrap();
    let reference =
        MessageReference::new(session, "m".repeat(512), "a".repeat(4096), "p".repeat(128)).unwrap();
    let token = reference.to_token();
    let parsed: MessageReference = token
        .parse()
        .expect("a reference accepted at its field bounds must round-trip");
    assert_eq!(parsed, reference);
}

/// A continuation Core issued for cursors within the WIRE bound must be
/// accepted when a consumer resumes it; otherwise the first page cannot walk
/// the older history it advertised.
#[tokio::test]
async fn history_continuation_tokens_round_trip_at_cursor_bounds() {
    let (_directory, core, _access) = paired().await;
    let session = key(&core);
    let cut = "c".repeat(4096);
    let next = "n".repeat(4096);
    let continuation = core
        .page_continuation(
            &session,
            "projection-1",
            &cut,
            &next,
            HistorySource::Online,
            0,
            "",
        )
        .unwrap();
    let token = continuation.to_string();
    let parsed: HistoryContinuation = token
        .parse()
        .expect("a continuation issued for bounded cursors must round-trip");
    let binding = core
        .continuation_from_token(&parsed, &session, HistoryMode::Source)
        .expect("the round-tripped continuation must still bind");
    assert_eq!(binding.projection, "projection-1");
    assert_eq!(binding.cut, cut);
    assert_eq!(binding.next, next);
}
