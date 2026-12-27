//! Background session-alert detection support.
//!
//! The Host raises one desensitized activity phase per managed session without
//! needing an active Device watch. This module owns the authority-scoped list of
//! sessions worth watching and fences one live adapter connection for a target;
//! the transport-side monitor in
//! [`crate::transport::router::session_alerts`] consumes the adapter watch and
//! publishes transitions to Access.

use std::sync::Arc;

use crate::adapter::AttachedInstance;
use crate::error::{HubError, HubResult};
use crate::store::Availability;
use crate::types::AuthorityId;

use super::Hub;

/// One session the background alert detector should observe.
///
/// Native identifiers stay inside the Hub: the transport only uses
/// `session_public` for the deterministic route key and `session_native` for the
/// adapter watch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AlertTarget {
    pub(crate) authority: String,
    pub(crate) instance: String,
    pub(crate) incarnation: String,
    pub(crate) visibility_generation: u64,
    pub(crate) registration: String,
    pub(crate) session_public: String,
    pub(crate) session_native: String,
}

impl AlertTarget {
    /// Stable identity of one observable instance incarnation/generation.
    pub(crate) fn instance_key(&self) -> String {
        format!(
            "{}|{}|{}|{}",
            self.authority, self.instance, self.incarnation, self.visibility_generation
        )
    }

    /// Stable identity of one observable session incarnation. A generation,
    /// incarnation or authority change produces a different key so the monitor
    /// replaces its watch instead of forwarding stale state.
    pub(crate) fn key(&self) -> String {
        format!("{}|{}", self.instance_key(), self.session_public)
    }
}

impl Hub {
    /// Sessions currently eligible for background alert detection.
    ///
    /// Only checked, live (or stale-but-attached) instances contribute, and only
    /// their active sessions at the current incarnation. This reads local state
    /// only; it never invokes an adapter.
    pub(crate) fn alert_targets(&self) -> HubResult<Vec<AlertTarget>> {
        self.ensure_open()?;
        let Some(binding) = self.authority.current() else {
            return Ok(Vec::new());
        };
        let authority: AuthorityId = binding.authority;
        let mut targets = Vec::new();
        for instance in self.registry.checked(&authority)? {
            if !matches!(
                instance.availability,
                Availability::Online | Availability::Stale
            ) {
                continue;
            }
            if self.registry.live_for_row(&authority, &instance)?.is_none() {
                continue;
            }
            for session in self
                .store
                .sessions_for_instance(authority.as_str(), &instance.registration)?
            {
                if !session.active || session.incarnation != instance.incarnation {
                    continue;
                }
                targets.push(AlertTarget {
                    authority: authority.as_str().to_owned(),
                    instance: instance.public_id.clone(),
                    incarnation: instance.incarnation.clone(),
                    visibility_generation: instance.visibility_generation,
                    registration: instance.registration.clone(),
                    session_public: session.public_id,
                    session_native: session.native_id,
                });
            }
        }
        targets.sort_by_key(|target| target.key());
        targets.dedup_by(|left, right| left.key() == right.key());
        Ok(targets)
    }

    /// Fence one live adapter connection for an alert target.
    ///
    /// A concurrent uncheck, incarnation change or authority switch makes this
    /// fail with the same classes a watch would report, so the detector stops
    /// instead of observing a replaced source.
    pub(crate) fn alert_attached(&self, target: &AlertTarget) -> HubResult<Arc<AttachedInstance>> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        if binding.authority.as_str() != target.authority {
            return Err(HubError::StaleTarget);
        }
        self.registry.fence(
            &binding.authority,
            &target.instance,
            &target.incarnation,
            target.visibility_generation,
        )
    }
}
