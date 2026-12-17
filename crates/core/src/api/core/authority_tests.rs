use super::messaging::AuthorityDelivery;
use super::*;

#[test]
fn authority_renewal_lands_at_the_half_life() {
    assert_eq!(
        Core::authority_renewal_instant(1_700_000_000_000, 1_700_000_300_000),
        1_700_000_150_000
    );
    // An inverted document still yields a deterministic instant; expiry
    // validation rejects it before this helper is reached in production.
    assert_eq!(
        Core::authority_renewal_instant(1_700_000_300_000, 1_700_000_000_000),
        1_700_000_150_000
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
                Ok(Core::authority_renewal_instant(now, now + 60_000))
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
