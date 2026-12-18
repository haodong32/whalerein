//! One fence for asynchronous results scoped to an identity and Cloud account.
//!
//! Every asynchronous AppState read captures a [`ScopeToken`] under the state
//! lock before it starts and applies its result through one commit entry point
//! that validates the token first. The identity epoch advances in the same
//! transition that clears identity-scoped stores, and the existing Cloud store
//! account generation advances on every Cloud account identity change
//! (including a shell-applied change). This replaces the hand-written
//! identity/account checks the controller used to repeat per store.

/// Monotonic identity epoch.
///
/// The epoch lives in [`crate::app_state::stores::AppState`] so it advances in
/// the same transition that clears identity-scoped stores: a result started
/// before a forget/revoke can never observe the new epoch.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct IdentityEpoch(u64);

impl IdentityEpoch {
    /// The next epoch, used by an identity reset.
    pub(crate) fn advance(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

/// How strictly a result is tied to the Cloud account that was current when the
/// operation started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccountScope {
    /// The account identity (key and generation) must still be the same. A
    /// signed-out start only accepts a still-signed-out shell.
    Same,
    /// The same signed-in account must still be current. A signed-out start
    /// never applies.
    SignedIn,
    /// A per-account read: a same-account result and the retained
    /// signed-out/ending review state of that same account apply, but a
    /// different signed-in account or another account's review state never
    /// does.
    ReadOrReview,
}

/// Cloud account identity and epoch captured when an operation begins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccountEpoch {
    key: Option<(String, String)>,
    generation: u64,
    scope: AccountScope,
}

impl AccountEpoch {
    pub(crate) fn new(key: Option<(String, String)>, generation: u64, scope: AccountScope) -> Self {
        Self {
            key,
            generation,
            scope,
        }
    }

    fn accepts(
        &self,
        current_key: Option<&(String, String)>,
        current_review_key: Option<&(String, String)>,
        current_generation: u64,
    ) -> bool {
        match self.scope {
            AccountScope::Same => {
                self.key.as_ref() == current_key && self.generation == current_generation
            }
            AccountScope::SignedIn => {
                self.key.is_some()
                    && self.key.as_ref() == current_key
                    && self.generation == current_generation
            }
            AccountScope::ReadOrReview => match (self.key.as_ref(), current_key) {
                (Some(expected), Some(current)) => {
                    expected == current && self.generation == current_generation
                }
                (None, Some(_)) => false,
                // A read may still settle into the retained signed-out review
                // state that its own account's sign-out or self-revocation
                // produced. Another account's ending, or a confirmed sign-out,
                // carries no matching review state and must not accept it.
                (Some(expected), None) => current_review_key == Some(expected),
                (None, None) => true,
            },
        }
    }
}

/// Identity and account fence attached to one asynchronous result.
#[derive(Debug, Clone)]
pub(crate) struct ScopeToken {
    /// `None` for a Cloud-account operation: the account is not a device
    /// credential, so forgetting or revoking this device must not drop its
    /// results. The account epoch alone fences it.
    identity: Option<IdentityEpoch>,
    account: Option<AccountEpoch>,
}

impl ScopeToken {
    /// A result that is scoped to the current identity only.
    pub(crate) fn identity(identity: IdentityEpoch) -> Self {
        Self {
            identity: Some(identity),
            account: None,
        }
    }

    /// A result that is scoped to the current identity and Cloud account.
    pub(crate) fn account(identity: IdentityEpoch, account: AccountEpoch) -> Self {
        Self {
            identity: Some(identity),
            account: Some(account),
        }
    }

    /// A result that is scoped to the Cloud account only. It survives a device
    /// forget or revoke and is rejected by any account identity change.
    pub(crate) fn account_only(account: AccountEpoch) -> Self {
        Self {
            identity: None,
            account: Some(account),
        }
    }

    /// The Cloud account key captured with the token, for result payload checks.
    pub(crate) fn account_key(&self) -> Option<&(String, String)> {
        self.account
            .as_ref()
            .and_then(|account| account.key.as_ref())
    }

    /// True when the result still belongs to the current identity/account.
    pub(crate) fn accepts(
        &self,
        current_identity: IdentityEpoch,
        current_account_key: Option<&(String, String)>,
        current_review_key: Option<&(String, String)>,
        current_account_generation: u64,
    ) -> bool {
        if self
            .identity
            .is_some_and(|identity| identity != current_identity)
        {
            return false;
        }
        match &self.account {
            None => true,
            Some(account) => account.accepts(
                current_account_key,
                current_review_key,
                current_account_generation,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(account: &str) -> (String, String) {
        (account.to_owned(), "issuer".to_owned())
    }

    #[test]
    fn an_identity_epoch_token_rejects_every_later_epoch() {
        let epoch = IdentityEpoch::default();
        let token = ScopeToken::identity(epoch);
        assert!(token.accepts(epoch, None, None, 0));
        assert!(!token.accepts(epoch.advance(), None, None, 0));
    }

    #[test]
    fn an_account_only_token_survives_an_identity_reset() {
        let epoch = IdentityEpoch::default();
        let account = AccountEpoch::new(Some(key("a")), 3, AccountScope::Same);
        let token = ScopeToken::account_only(account);
        assert!(token.accepts(epoch.advance(), Some(&key("a")), None, 3));
        assert!(!token.accepts(epoch, Some(&key("b")), None, 3));
        assert!(!token.accepts(epoch, Some(&key("a")), None, 4));
    }

    #[test]
    fn a_same_account_token_requires_key_and_generation() {
        let token = ScopeToken::account(
            IdentityEpoch::default(),
            AccountEpoch::new(Some(key("a")), 3, AccountScope::Same),
        );
        assert!(token.accepts(IdentityEpoch::default(), Some(&key("a")), None, 3));
        assert!(!token.accepts(IdentityEpoch::default(), Some(&key("b")), None, 3));
        assert!(!token.accepts(IdentityEpoch::default(), Some(&key("a")), None, 4));
        assert!(!token.accepts(IdentityEpoch::default(), None, None, 3));

        let signed_out = ScopeToken::account(
            IdentityEpoch::default(),
            AccountEpoch::new(None, 5, AccountScope::Same),
        );
        assert!(signed_out.accepts(IdentityEpoch::default(), None, None, 5));
        assert!(!signed_out.accepts(IdentityEpoch::default(), None, None, 6));
    }

    #[test]
    fn a_signed_in_token_never_accepts_a_signed_out_start() {
        let token = ScopeToken::account(
            IdentityEpoch::default(),
            AccountEpoch::new(None, 1, AccountScope::SignedIn),
        );
        assert!(!token.accepts(IdentityEpoch::default(), None, None, 1));

        let token = ScopeToken::account(
            IdentityEpoch::default(),
            AccountEpoch::new(Some(key("a")), 1, AccountScope::SignedIn),
        );
        assert!(token.accepts(IdentityEpoch::default(), Some(&key("a")), None, 1));
        assert!(!token.accepts(IdentityEpoch::default(), None, None, 1));
    }

    #[test]
    fn a_read_token_may_settle_into_the_signed_out_review_state() {
        let token = ScopeToken::account(
            IdentityEpoch::default(),
            AccountEpoch::new(Some(key("a")), 2, AccountScope::ReadOrReview),
        );
        assert!(token.accepts(IdentityEpoch::default(), Some(&key("a")), None, 2));
        assert!(!token.accepts(IdentityEpoch::default(), Some(&key("b")), None, 3));
        assert!(token.accepts(IdentityEpoch::default(), None, Some(&key("a")), 3));
        assert!(
            !token.accepts(IdentityEpoch::default(), None, Some(&key("b")), 3),
            "another account's retained review state must not accept this read"
        );
        assert!(
            !token.accepts(IdentityEpoch::default(), None, None, 3),
            "a confirmed sign-out retains no review state for this read"
        );

        let signed_out = ScopeToken::account(
            IdentityEpoch::default(),
            AccountEpoch::new(None, 4, AccountScope::ReadOrReview),
        );
        assert!(signed_out.accepts(IdentityEpoch::default(), None, None, 4));
        assert!(!signed_out.accepts(
            IdentityEpoch::default(),
            Some(&key("a")),
            Some(&key("a")),
            4
        ));
    }
}
