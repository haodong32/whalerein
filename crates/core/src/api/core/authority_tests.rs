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
