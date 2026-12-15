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
