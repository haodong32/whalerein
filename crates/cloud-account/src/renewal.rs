//! The one permit-renewal policy shared by every Cloud account client.
//!
//! A client caches a Cloud permit with a server-issued TTL and renews it before
//! it expires. The lead time must scale with the TTL (a fixed lead can exceed a
//! short server TTL) and has hard bounds so neither a very long nor a very
//! short TTL produces a pathological schedule. This module is pure: callers
//! pass clock values in seconds, so the policy is unit-testable without a
//! clock or network.

/// Smallest renewal lead, even for a very short permit TTL.
pub const MIN_RENEW_LEAD_SECS: u64 = 10;
/// Largest renewal lead, even for a very long permit TTL.
pub const MAX_RENEW_LEAD_SECS: u64 = 60;
/// Below this distance to expiry a permit is no longer usable for new calls;
/// only a foreground-visible renewal may run.
pub const HARD_RENEW_LEAD_SECS: u64 = 5;

/// Wall-clock instant when background renewal should start.
///
/// The lead is one third of the TTL clamped to
/// [`MIN_RENEW_LEAD_SECS`]..=[`MAX_RENEW_LEAD_SECS`], which keeps the schedule
/// proportional to whatever `PermissionTTL` the server issued.
pub fn compute_renew_after(now: u64, expires_at: u64) -> u64 {
    let ttl = expires_at.saturating_sub(now);
    let lead = (ttl / 3).clamp(MIN_RENEW_LEAD_SECS, MAX_RENEW_LEAD_SECS);
    expires_at.saturating_sub(lead)
}

/// Stored renewal instant, or the minimum-lead fallback for a legacy cache
/// entry that predates `renew_after`.
pub fn effective_renew_after(renew_after: u64, expires_at: u64) -> u64 {
    if renew_after > 0 {
        renew_after
    } else {
        expires_at.saturating_sub(MIN_RENEW_LEAD_SECS)
    }
}

/// True while a cached permit does not yet need renewal.
///
/// A permit that expires exactly when the Cloud session expires is kept: that
/// permit cannot outlive the session, so renewing it early buys nothing.
pub fn is_fresh(expires_at: u64, renew_after: u64, now: u64, session_expires: u64) -> bool {
    expires_at > now
        && (now < effective_renew_after(renew_after, expires_at) || expires_at == session_expires)
}

/// True while a cached permit can serve foreground calls while a background
/// renewal refreshes it.
pub fn is_usable(expires_at: u64, now: u64, session_expires: u64) -> bool {
    expires_at > now.saturating_add(HARD_RENEW_LEAD_SECS)
        || (expires_at > now && expires_at == session_expires)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_ttls_clamp_to_the_maximum_lead() {
        assert_eq!(
            compute_renew_after(1_000, 1_000 + 3_600),
            3_600 + 1_000 - 60
        );
        assert_eq!(compute_renew_after(1_000, 1_000 + 180), 1_180 - 60);
    }

    #[test]
    fn short_ttls_clamp_to_the_minimum_lead() {
        assert_eq!(compute_renew_after(1_000, 1_000 + 21), 1_021 - 10);
        assert_eq!(compute_renew_after(1_000, 1_000 + 3), 1_003 - 10);
    }

    #[test]
    fn mid_ttl_uses_one_third() {
        assert_eq!(compute_renew_after(1_000, 1_000 + 90), 1_090 - 30);
    }

    #[test]
    fn a_stored_renew_after_wins_over_the_fallback() {
        assert_eq!(effective_renew_after(500, 1_000), 500);
        assert_eq!(effective_renew_after(0, 1_000), 990);
    }

    #[test]
    fn freshness_is_false_at_and_after_the_instant() {
        let expires = 1_000;
        let renew = 900;
        assert!(is_fresh(expires, renew, 899, 2_000));
        assert!(!is_fresh(expires, renew, 900, 2_000));
        assert!(!is_fresh(expires, renew, 1_000, 2_000));
    }

    #[test]
    fn a_permit_bound_to_the_session_expiry_stays_fresh_until_it_expires() {
        assert!(is_fresh(1_000, 990, 995, 1_000));
        assert!(!is_fresh(1_000, 990, 1_000, 1_000));
    }

    #[test]
    fn usability_requires_the_hard_lead_unless_bound_to_the_session() {
        assert!(is_usable(1_000, 990, 2_000));
        assert!(is_usable(1_000, 994, 2_000));
        assert!(!is_usable(1_000, 995, 2_000));
        assert!(is_usable(1_000, 997, 1_000));
        assert!(!is_usable(1_000, 1_000, 1_000));
    }
}
