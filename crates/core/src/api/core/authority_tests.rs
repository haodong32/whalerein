use super::messaging::{AuthorityDelivery, AuthorityRenewal, AuthorityWindow};
use super::*;

/// Build one signed-authority fixture whose window is anchored at `now`.
fn authority_window(now: i64, issued_offset_ms: i64, lifetime_ms: i64) -> AuthorityWindow {
    let issued_at_unix_ms = now.saturating_add(issued_offset_ms);
    AuthorityWindow {
        issued_at_unix_ms,
        expires_at_unix_ms: issued_at_unix_ms.saturating_add(lifetime_ms),
    }
}

#[test]
fn authority_renewal_lands_at_seventy_percent_of_the_signed_lifetime() {
    // A 300s window renews after 210s, not at the old half-life (150s).
    assert_eq!(
        Core::authority_renewal_instant(1_700_000_000_000, 1_700_000_300_000),
        1_700_000_210_000
    );
    // A 60s production authority renews at ~42s.
    assert_eq!(
        Core::authority_renewal_instant(1_700_000_000_000, 1_700_000_060_000),
        1_700_000_042_000
    );
    // The instant is monotone in the lifetime and never regresses below
    // issuance for a positive window.
    let mut previous = i64::MIN;
    for lifetime in [100, 60_000, 60_001, 300_000] {
        let instant =
            Core::authority_renewal_instant(1_700_000_000_000, 1_700_000_000_000 + lifetime);
        assert!(
            instant > 1_700_000_000_000,
            "renewal must stay after issuance"
        );
        assert!(
            instant >= previous,
            "a longer lifetime must not renew earlier"
        );
        previous = instant;
    }
    // A defensive inverted window reports its expiry (already stale) rather
    // than a renewal instant between impossible bounds; delivery validation
    // rejects it before production reaches this helper.
    assert_eq!(
        Core::authority_renewal_instant(1_700_000_300_000, 1_700_000_000_000),
        1_700_000_000_000
    );
}

#[test]
fn a_reused_channel_renews_in_background_past_seventy_percent_and_waits_near_expiry() {
    let now = 1_700_000_100_000;
    // 43s elapsed of a 60s window, 17s left: background, never blocking.
    assert_eq!(
        Core::authority_renewal_decision(authority_window(now, -43_000, 60_000), now),
        AuthorityRenewal::Background
    );
    // 20s elapsed of a 60s window: nothing to do yet.
    assert_eq!(
        Core::authority_renewal_decision(authority_window(now, -20_000, 60_000), now),
        AuthorityRenewal::None
    );
    // The 70% boundary itself is due.
    assert_eq!(
        Core::authority_renewal_decision(authority_window(now, -42_000, 60_000), now),
        AuthorityRenewal::Background
    );
    // 4s of validity left: the next proof_expected dispatch would be denied,
    // so the caller must wait for the renewal.
    assert_eq!(
        Core::authority_renewal_decision(authority_window(now, -56_000, 60_000), now),
        AuthorityRenewal::Blocking
    );
    // An already expired permit is blocking, not background.
    assert_eq!(
        Core::authority_renewal_decision(authority_window(now, -70_000, 60_000), now),
        AuthorityRenewal::Blocking
    );
}

#[tokio::test]
async fn standalone_device_tokens_need_no_cloud_authority() {
    let directory = tempfile::tempdir().unwrap();
    let (core, _secrets) = super::test_support::core(directory.path());
    let authority = core.fetch_authority_for_handshake("host-1").await.unwrap();
    assert!(
        authority.is_none(),
        "a standalone device token stages no authority and sends an empty message-1 field"
    );
}

#[test]
fn authority_delivery_is_reused_until_the_renewal_instant() {
    assert_eq!(
        Core::authority_delivery_state(0, 1_000, 7, 999),
        AuthorityDelivery::Fresh
    );
    assert_eq!(
        Core::authority_delivery_state(7, 1_000, 7, 999),
        AuthorityDelivery::Fresh
    );
    assert_eq!(
        Core::authority_delivery_state(7, 1_000, 7, 1_000),
        AuthorityDelivery::Stale
    );
}

#[test]
fn a_host_restart_invalidates_the_cached_authority() {
    // The Host stages authorities in memory; a new connection generation means
    // the previously staged copy is gone and must be fetched again.
    assert_eq!(
        Core::authority_delivery_state(3, 9_999, 4, 1),
        AuthorityDelivery::GenerationChanged
    );
    // An authority recorded before the first connection stays valid for it.
    assert_eq!(
        Core::authority_delivery_state(0, 9_999, 4, 1),
        AuthorityDelivery::Fresh
    );
}

fn fetched_authority(now: i64) -> (Vec<u8>, AuthorityWindow) {
    (vec![0x42; 128], authority_window(now, 0, 60_000))
}

#[tokio::test]
async fn concurrent_authority_fetches_coalesce_per_host_without_relaying() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let directory = tempfile::tempdir().unwrap();
    let (core, _secrets) = super::test_support::core(directory.path());
    let mints = Arc::new(AtomicUsize::new(0));

    let fetch = |host_id: &'static str| {
        let core = core.clone();
        let mints = mints.clone();
        async move {
            core.authority_for_handshake_with("session-1", host_id, move |now| async move {
                mints.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(30)).await;
                Ok(fetched_authority(now))
            })
            .await
        }
    };

    let (a, b, c, d) = tokio::join!(
        fetch("host-1"),
        fetch("host-1"),
        fetch("host-1"),
        fetch("host-2"),
    );
    let a = a.unwrap();
    b.unwrap();
    c.unwrap();
    d.unwrap();

    // Three concurrent callers for host-1 coalesce into one Central fetch,
    // while host-2 proceeds independently. No Access relay is involved on the
    // handshake path at all.
    assert_eq!(mints.load(Ordering::SeqCst), 2);
    assert_eq!(a.0.len(), 128);
    assert_eq!(a.1.expires_at_unix_ms - a.1.issued_at_unix_ms, 60_000);

    // A cached authority with enough validity left for a handshake is reused
    // rather than re-fetched.
    let cached = core
        .authority_for_handshake_with("session-1", "host-1", {
            let mints = mints.clone();
            move |now| async move {
                mints.fetch_add(1, Ordering::SeqCst);
                Ok(fetched_authority(now))
            }
        })
        .await
        .unwrap();
    assert_eq!(cached.0, a.0);
    assert_eq!(mints.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn an_inverted_authority_window_is_rejected_before_it_is_cached() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let directory = tempfile::tempdir().unwrap();
    let (core, _secrets) = super::test_support::core(directory.path());
    let calls = Arc::new(AtomicUsize::new(0));
    let first = Arc::clone(&calls);
    let error = core
        .authority_for_handshake_with("session-1", "host-1", move |now| async move {
            first.fetch_add(1, Ordering::SeqCst);
            Ok((
                vec![1; 8],
                AuthorityWindow {
                    issued_at_unix_ms: now + 60_000,
                    expires_at_unix_ms: now + 30_000,
                },
            ))
        })
        .await
        .expect_err("an authority issued after its own expiry must be rejected");
    assert_eq!(error.code(), "protocol_version_incompatible");

    let second = Arc::clone(&calls);
    core.authority_for_handshake_with("session-1", "host-1", move |now| async move {
        second.fetch_add(1, Ordering::SeqCst);
        Ok(fetched_authority(now))
    })
    .await
    .expect("a valid authority is still fetched");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "a rejected authority window must not populate the cache"
    );
}

#[tokio::test]
async fn a_zero_lifetime_authority_window_is_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let (core, _secrets) = super::test_support::core(directory.path());
    let error = core
        .authority_for_handshake_with("session-1", "host-1", |now| async move {
            Ok((
                vec![1; 8],
                AuthorityWindow {
                    issued_at_unix_ms: now,
                    expires_at_unix_ms: now,
                },
            ))
        })
        .await
        .expect_err("an authority with no valid interval must be rejected");
    assert_eq!(error.code(), "protocol_version_incompatible");
}

#[tokio::test]
async fn a_new_handshake_does_not_reuse_a_permit_that_could_expire_mid_handshake() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let directory = tempfile::tempdir().unwrap();
    let (core, _secrets) = super::test_support::core(directory.path());
    let mints = Arc::new(AtomicUsize::new(0));
    let now = crate::util::now_unix_ms();
    // Cached permit with only 25s left: less than the 30s handshake budget plus
    // the expiry margin, so a new channel must fetch a fresh one (the Host
    // re-checks `expires > now` when it verifies message 3).
    core.cache_authority_for_test(
        "session-1",
        "host-1",
        now.saturating_sub(35_000),
        now.saturating_add(25_000),
        vec![0x11; 16],
    )
    .unwrap();
    let first = mints.clone();
    let (raw, window) = core
        .authority_for_handshake_with("session-1", "host-1", move |now| async move {
            first.fetch_add(1, Ordering::SeqCst);
            Ok((vec![0x22; 16], authority_window(now, 0, 60_000)))
        })
        .await
        .unwrap();
    assert_eq!(
        mints.load(Ordering::SeqCst),
        1,
        "a permit with less than the handshake budget left must be re-fetched"
    );
    assert_eq!(raw, vec![0x22; 16]);
    assert_eq!(window.expires_at_unix_ms - window.issued_at_unix_ms, 60_000);

    // A cached permit with ample validity is reused instead.
    core.cache_authority_for_test(
        "session-1",
        "host-1",
        now,
        now.saturating_add(60_000),
        vec![0x33; 16],
    )
    .unwrap();
    let second = mints.clone();
    let (raw, _) = core
        .authority_for_handshake_with("session-1", "host-1", move |now| async move {
            second.fetch_add(1, Ordering::SeqCst);
            Ok((vec![0x44; 16], authority_window(now, 0, 60_000)))
        })
        .await
        .unwrap();
    assert_eq!(mints.load(Ordering::SeqCst), 1, "a fresh permit is reused");
    assert_eq!(raw, vec![0x33; 16]);
}

#[tokio::test]
async fn a_freshly_minted_permit_with_too_little_life_fails_closed() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let directory = tempfile::tempdir().unwrap();
    let (core, _secrets) = super::test_support::core(directory.path());
    let mints = Arc::new(AtomicUsize::new(0));
    // Central minted a permit with 10s of life: it can expire between message 1
    // and message 3, which the Host rejects terminally. The fetch must fail
    // retryable instead of staging it and poisoning the handshake.
    let first = mints.clone();
    let error = core
        .authority_for_handshake_with("session-1", "host-1", move |now| async move {
            first.fetch_add(1, Ordering::SeqCst);
            Ok((vec![0x55; 16], authority_window(now, 0, 10_000)))
        })
        .await
        .expect_err("a too-short freshly minted permit must fail closed");
    assert_eq!(error.code(), "unavailable");
    assert!(
        error.is_retryable_transport(),
        "the caller may retry once Central mints a usable permit"
    );
    assert_eq!(mints.load(Ordering::SeqCst), 1);

    // Nothing was cached, and a later usable mint still succeeds.
    let second = mints.clone();
    let (raw, _) = core
        .authority_for_handshake_with("session-1", "host-1", move |now| async move {
            second.fetch_add(1, Ordering::SeqCst);
            Ok((vec![0x66; 16], authority_window(now, 0, 60_000)))
        })
        .await
        .unwrap();
    assert_eq!(raw, vec![0x66; 16]);
    assert_eq!(mints.load(Ordering::SeqCst), 2);
}
