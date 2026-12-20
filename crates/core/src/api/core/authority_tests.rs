use super::messaging::{AuthorityDelivery, AuthorityWindow};
use super::*;

#[test]
fn authority_renewal_lands_at_the_half_life() {
    assert_eq!(
        Core::authority_renewal_instant(1_700_000_000_000, 1_700_000_300_000),
        1_700_000_150_000
    );
    // A defensive inverted window reports its expiry (already stale) rather
    // than a renewal instant between impossible bounds; delivery validation
    // rejects it before production reaches this helper.
    assert_eq!(
        Core::authority_renewal_instant(1_700_000_300_000, 1_700_000_000_000),
        1_700_000_000_000
    );
}

#[tokio::test]
async fn standalone_device_tokens_need_no_cloud_authority() {
    let directory = tempfile::tempdir().unwrap();
    let (core, _secrets) = super::test_support::core(directory.path());
    core.deliver_authority("host-1").await.unwrap();
}

#[test]
fn authority_delivery_is_reused_until_the_half_life() {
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
fn a_host_restart_invalidates_the_cached_authority_delivery() {
    // The Host stages authorities in memory; a new connection generation means
    // the previously relayed copy is gone and must be delivered again.
    assert_eq!(
        Core::authority_delivery_state(3, 9_999, 4, 1),
        AuthorityDelivery::GenerationChanged
    );
    // A delivery recorded before the first connection stays valid for it.
    assert_eq!(
        Core::authority_delivery_state(0, 9_999, 4, 1),
        AuthorityDelivery::Fresh
    );
}

#[tokio::test]
async fn concurrent_authority_deliveries_coalesce_per_host() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let directory = tempfile::tempdir().unwrap();
    let (core, _secrets) = super::test_support::core(directory.path());
    let mints = Arc::new(AtomicUsize::new(0));

    let deliver = |host_id: &'static str| {
        let core = core.clone();
        let mints = mints.clone();
        async move {
            core.deliver_authority_with("session-1", host_id, move |now| async move {
                mints.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(30)).await;
                Ok(AuthorityWindow {
                    issued_at_unix_ms: now,
                    expires_at_unix_ms: now + 60_000,
                })
            })
            .await
        }
    };

    let (a, b, c, d) = tokio::join!(
        deliver("host-1"),
        deliver("host-1"),
        deliver("host-1"),
        deliver("host-2"),
    );
    a.unwrap();
    b.unwrap();
    c.unwrap();
    d.unwrap();

    // Three concurrent callers for host-1 coalesce into one mint+relay, while
    // host-2 proceeds independently.
    assert_eq!(mints.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn an_inverted_authority_window_is_rejected_before_delivery_is_cached() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let directory = tempfile::tempdir().unwrap();
    let (core, _secrets) = super::test_support::core(directory.path());
    let calls = Arc::new(AtomicUsize::new(0));
    let first = Arc::clone(&calls);
    let error = core
        .deliver_authority_with("session-1", "host-1", move |now| async move {
            first.fetch_add(1, Ordering::SeqCst);
            Ok(AuthorityWindow {
                issued_at_unix_ms: now + 60_000,
                expires_at_unix_ms: now + 30_000,
            })
        })
        .await
        .expect_err("an authority issued after its own expiry must be rejected");
    assert_eq!(error.code(), "protocol_version_incompatible");

    let second = Arc::clone(&calls);
    core.deliver_authority_with("session-1", "host-1", move |now| async move {
        second.fetch_add(1, Ordering::SeqCst);
        Ok(AuthorityWindow {
            issued_at_unix_ms: now,
            expires_at_unix_ms: now + 60_000,
        })
    })
    .await
    .expect("a valid authority still delivers");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "a rejected authority window must not populate the delivery cache"
    );
}

#[tokio::test]
async fn a_zero_lifetime_authority_window_is_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let (core, _secrets) = super::test_support::core(directory.path());
    let error = core
        .deliver_authority_with("session-1", "host-1", |now| async move {
            Ok(AuthorityWindow {
                issued_at_unix_ms: now,
                expires_at_unix_ms: now,
            })
        })
        .await
        .expect_err("an authority with no valid interval must be rejected");
    assert_eq!(error.code(), "protocol_version_incompatible");
}
