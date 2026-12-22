//! Per-instance inventory reconciliation.
//!
//! Membership is replaced only by the completed final page for the same scope
//! and visibility generation, including an explicitly complete empty page.
//! Partial pages insert or refresh the rows they observed and retain prior
//! unobserved rows marked stale; timeouts and disconnects retain prior rows
//! stale without adding anything. Unsharing removes the scope immediately. A
//! page captured for an older generation can never restore rows, because the
//! store re-checks the checked flag and generation inside the replacement
//! transaction.
//!
//! Visibility is computed per device request from one instance at a time. There
//! is no whole-Host cache fallback: an offline or partial instance contributes
//! only its own authorized rows.

use std::fmt;
use std::sync::Arc;

use crate::error::HubResult;
use crate::store::{Availability, InstanceRow, SessionRow, Store};
use crate::types::{Completeness, SessionPage, StoreKind};

/// Outcome of applying one inventory page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InventoryApply {
    /// True when the page was applied to this instance at the requested
    /// generation. A rejected page (`stale-generation`, `unshared`) must never
    /// promote availability or expose rows.
    pub applied: bool,
    /// True when the page replaced membership.
    pub replaced: bool,
    /// Stable reason for diagnostics: `complete`, `partial`, `stale-generation`
    /// or `unshared`.
    pub reason: &'static str,
}

impl InventoryApply {
    fn applied_partial() -> Self {
        Self {
            applied: true,
            replaced: false,
            reason: "partial",
        }
    }

    fn rejected(reason: &'static str) -> Self {
        Self {
            applied: false,
            replaced: false,
            reason,
        }
    }

    /// Availability that this apply outcome proves for the instance.
    ///
    /// A complete replacement always proves reachability. A cold first page
    /// proves it only when the page was actually applied: keeping that row
    /// `Stale` would hide running/confirmation state from the active-first page
    /// while backfill runs. Every other outcome, including rejected pages
    /// (`stale-generation`, `unshared`), leaves the row `Stale` and must never
    /// promote it.
    pub fn observed_availability(self, cold_first_page: bool) -> Availability {
        if self.replaced || (cold_first_page && self.applied) {
            Availability::Online
        } else {
            Availability::Stale
        }
    }
}

/// Per-instance inventory service.
pub struct Inventory {
    store: Arc<Store>,
}

impl fmt::Debug for Inventory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inventory").finish_non_exhaustive()
    }
}

impl Inventory {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }

    /// Apply a fetched page captured at `generation`.
    ///
    /// Complete pages replace membership. Partial pages keep membership, add or
    /// refresh observed rows and leave unobserved prior rows stale. Both are
    /// ignored when the instance was unchecked or the generation moved while
    /// the page was being fetched.
    pub fn apply_page(
        &self,
        authority: &str,
        instance: &InstanceRow,
        generation: u64,
        page: &SessionPage,
    ) -> HubResult<InventoryApply> {
        match page.completeness {
            Completeness::Complete => {
                if self.store.replace_instance_inventory(
                    authority,
                    &instance.registration,
                    generation,
                    &instance.incarnation,
                    &page.sessions,
                )? {
                    return Ok(InventoryApply {
                        applied: true,
                        replaced: true,
                        reason: "complete",
                    });
                }
            }
            Completeness::Partial => {
                if self.store.apply_partial_inventory(
                    authority,
                    &instance.registration,
                    generation,
                    &instance.incarnation,
                    &page.sessions,
                )? {
                    return Ok(InventoryApply::applied_partial());
                }
            }
        }
        let current = self
            .store
            .instance_by_public(authority, &instance.public_id)?;
        let reason = match current {
            Some(row) if !row.checked => "unshared",
            Some(row) if row.visibility_generation != generation => "stale-generation",
            _ => "partial",
        };
        Ok(InventoryApply::rejected(reason))
    }

    /// Apply one cold first page without complete membership.
    ///
    /// A partial first page on a cold inventory must still expose its rows and
    /// keep the previous membership; only a final page may replace it.
    pub fn apply_first_page(
        &self,
        authority: &str,
        instance: &InstanceRow,
        generation: u64,
        page: &SessionPage,
    ) -> HubResult<InventoryApply> {
        let applied = self.store.apply_first_inventory_page(
            authority,
            &instance.registration,
            generation,
            &instance.incarnation,
            &page.sessions,
        )?;
        if applied {
            return Ok(InventoryApply::applied_partial());
        }
        let current = self
            .store
            .instance_by_public(authority, &instance.public_id)?;
        let reason = match current {
            Some(row) if !row.checked => "unshared",
            Some(row) if row.visibility_generation != generation => "stale-generation",
            _ => "partial",
        };
        Ok(InventoryApply::rejected(reason))
    }

    /// Authorized rows for one instance at its current generation.
    ///
    /// Rows from a shared store are disclosed only when their membership is
    /// proved for this instance or the owner explicitly opted into that store.
    pub fn visible_sessions(
        &self,
        authority: &str,
        instance: &InstanceRow,
    ) -> HubResult<Vec<SessionRow>> {
        if !instance.checked || instance.availability == Availability::Conflict {
            return Ok(Vec::new());
        }
        let rows = self
            .store
            .sessions_for_instance(authority, &instance.registration)?;
        let mut visible = Vec::new();
        for row in rows {
            if !row.active {
                continue;
            }
            let authorized = match &instance.store {
                StoreKind::Isolated => true,
                StoreKind::Shared { store_id, opt_in } => {
                    row.scope_proved
                        || (row.scope_store_id.as_deref() == Some(store_id.as_str())
                            && (*opt_in || self.store.store_consent(authority, store_id)?))
                }
            };
            if authorized {
                visible.push(row);
            }
        }
        Ok(visible)
    }

    /// Whether one exact row is visible now.
    pub fn is_visible(
        &self,
        authority: &str,
        instance: &InstanceRow,
        session: &SessionRow,
    ) -> HubResult<bool> {
        if !instance.checked
            || instance.availability == Availability::Conflict
            || !session.active
            || session.agent_id != instance.public_id
        {
            return Ok(false);
        }
        match &instance.store {
            StoreKind::Isolated => Ok(true),
            StoreKind::Shared { store_id, opt_in } => {
                if session.scope_proved {
                    return Ok(true);
                }
                if session.scope_store_id.as_deref() != Some(store_id.as_str()) {
                    return Ok(false);
                }
                Ok(*opt_in || self.store.store_consent(authority, store_id)?)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Availability, Store};
    use crate::types::{InstanceIdentity, NativeSessionId, ScopeProof, SessionSummary, StoreKind};
    use std::collections::BTreeSet;

    const AUTHORITY: &str = "cloud:acct:ws";

    fn fixture(store_kind: StoreKind) -> (tempfile::TempDir, Inventory, Arc<Store>, InstanceRow) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Arc::new(Store::open(&dir.path().join("hub.sqlite")).expect("store"));
        let identity = InstanceIdentity {
            product_key: "synthetic".into(),
            registration: "reg-1".into(),
            incarnation: "inc-1".into(),
            label: "Instance".into(),
            store: store_kind,
        };
        store
            .insert_instance(
                AUTHORITY,
                &identity,
                "public-instance",
                "fp",
                &BTreeSet::new(),
                Availability::Online,
            )
            .expect("instance");
        store
            .set_instance_checked(
                AUTHORITY,
                "public-instance",
                true,
                crate::util::now_unix_ms(),
            )
            .expect("check");
        let instance = store
            .instance_by_public(AUTHORITY, "public-instance")
            .expect("query")
            .expect("row");
        (dir, Inventory::new(store.clone()), store, instance)
    }

    fn summary(native: &str, proved: bool, store_id: Option<&str>) -> SessionSummary {
        SessionSummary {
            native_id: NativeSessionId(native.into()),
            title: native.into(),
            cwd: None,
            updated_at_unix_ms: 1,
            scope: ScopeProof {
                store_id: store_id.map(str::to_string),
                proved_membership: proved,
                evidence: "test".into(),
            },
            verified_target: proved,
            running: false,
            queued_prompts: 0,
            archived: false,
            needs_confirmation: false,
        }
    }

    #[test]
    fn complete_page_replaces_membership_including_empty() {
        let (_dir, inventory, _store, instance) = fixture(StoreKind::Isolated);
        let generation = instance.visibility_generation;
        let first = SessionPage {
            sessions: vec![summary("a", true, None), summary("b", true, None)],
            next_cursor: None,
            completeness: Completeness::Complete,
        };
        assert!(
            inventory
                .apply_page(AUTHORITY, &instance, generation, &first)
                .expect("apply")
                .replaced
        );
        assert_eq!(
            inventory
                .visible_sessions(AUTHORITY, &instance)
                .expect("rows")
                .len(),
            2
        );
        let empty = SessionPage {
            sessions: Vec::new(),
            next_cursor: None,
            completeness: Completeness::Complete,
        };
        assert!(
            inventory
                .apply_page(AUTHORITY, &instance, generation, &empty)
                .expect("apply")
                .replaced
        );
        assert!(inventory
            .visible_sessions(AUTHORITY, &instance)
            .expect("rows")
            .is_empty());
    }

    #[test]
    fn partial_page_inserts_observed_rows_and_keeps_unobserved_rows_stale() {
        let (_dir, inventory, _store, instance) = fixture(StoreKind::Isolated);
        let generation = instance.visibility_generation;
        let complete = SessionPage {
            sessions: vec![summary("a", true, None)],
            next_cursor: None,
            completeness: Completeness::Complete,
        };
        inventory
            .apply_page(AUTHORITY, &instance, generation, &complete)
            .expect("apply");
        let partial = SessionPage {
            sessions: vec![summary("b", true, None)],
            next_cursor: Some("next".into()),
            completeness: Completeness::Partial,
        };
        let apply = inventory
            .apply_page(AUTHORITY, &instance, generation, &partial)
            .expect("apply");
        assert!(apply.applied);
        assert!(!apply.replaced);
        assert_eq!(apply.reason, "partial");
        assert_eq!(apply.observed_availability(false), Availability::Stale);
        assert_eq!(apply.observed_availability(true), Availability::Online);
        let rows = inventory
            .visible_sessions(AUTHORITY, &instance)
            .expect("rows");
        assert_eq!(
            rows.len(),
            2,
            "a partial page must expose newly observed rows without dropping prior rows"
        );
        let a = rows
            .iter()
            .find(|row| row.native_id == "a")
            .expect("unobserved prior row remains visible");
        assert!(a.active, "a partial page must not deactivate prior rows");
        assert!(a.stale, "an unobserved prior row stays stale");
        let b = rows
            .iter()
            .find(|row| row.native_id == "b")
            .expect("newly observed row is visible");
        assert!(b.active);
        assert!(
            !b.stale,
            "a row observed on the live partial page must be fresh"
        );
    }

    #[test]
    fn shared_store_rows_require_proof_or_explicit_consent() {
        let (_dir, inventory, _store, instance) = fixture(StoreKind::Shared {
            store_id: "store-1".into(),
            opt_in: false,
        });
        let generation = instance.visibility_generation;
        let page = SessionPage {
            sessions: vec![
                summary("proved", true, Some("store-1")),
                summary("known", false, Some("store-1")),
            ],
            next_cursor: None,
            completeness: Completeness::Complete,
        };
        inventory
            .apply_page(AUTHORITY, &instance, generation, &page)
            .expect("apply");
        let rows = inventory
            .visible_sessions(AUTHORITY, &instance)
            .expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].native_id, "proved");
    }

    #[test]
    fn checking_a_profile_opt_in_exposes_only_sessions_in_its_store() {
        let (_dir, inventory, store, instance) = fixture(StoreKind::Shared {
            store_id: "desktop-store".into(),
            opt_in: true,
        });
        let page = SessionPage {
            sessions: vec![
                summary("saved", false, Some("desktop-store")),
                summary("other", false, Some("another-store")),
            ],
            next_cursor: None,
            completeness: Completeness::Complete,
        };
        inventory
            .apply_page(AUTHORITY, &instance, instance.visibility_generation, &page)
            .unwrap();
        let sessions = inventory.visible_sessions(AUTHORITY, &instance).unwrap();
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.native_id, "saved");
        assert!(!session.verified_target);
        assert!(inventory.is_visible(AUTHORITY, &instance, session).unwrap());

        store
            .set_instance_checked(AUTHORITY, &instance.public_id, false, 0)
            .unwrap();
        let unchecked = store
            .instance_by_public(AUTHORITY, &instance.public_id)
            .unwrap()
            .unwrap();
        assert!(inventory
            .visible_sessions(AUTHORITY, &unchecked)
            .unwrap()
            .is_empty());
        assert!(!inventory
            .is_visible(AUTHORITY, &unchecked, session)
            .unwrap());
    }

    #[test]
    fn unsharing_removes_rows_and_old_generation_cannot_restore_them() {
        let (_dir, inventory, store, instance) = fixture(StoreKind::Isolated);
        let generation = instance.visibility_generation;
        let page = SessionPage {
            sessions: vec![summary("a", true, None)],
            next_cursor: None,
            completeness: Completeness::Complete,
        };
        inventory
            .apply_page(AUTHORITY, &instance, generation, &page)
            .expect("apply");
        store
            .set_instance_checked(
                AUTHORITY,
                "public-instance",
                false,
                crate::util::now_unix_ms(),
            )
            .expect("uncheck");
        let unchecked = store
            .instance_by_public(AUTHORITY, "public-instance")
            .expect("query")
            .expect("row");
        let apply = inventory
            .apply_page(AUTHORITY, &unchecked, generation, &page)
            .expect("apply");
        assert!(!apply.applied);
        assert_eq!(apply.reason, "unshared");
        assert_eq!(apply.observed_availability(true), Availability::Stale);
        assert!(inventory
            .visible_sessions(AUTHORITY, &unchecked)
            .expect("rows")
            .is_empty());
    }

    #[test]
    fn stale_generation_is_ignored() {
        let (_dir, inventory, _store, instance) = fixture(StoreKind::Isolated);
        let page = SessionPage {
            sessions: vec![summary("late", true, None)],
            next_cursor: None,
            completeness: Completeness::Complete,
        };
        let apply = inventory
            .apply_page(
                AUTHORITY,
                &instance,
                instance.visibility_generation + 7,
                &page,
            )
            .expect("apply");
        assert!(!apply.applied);
        assert!(!apply.replaced);
        assert_eq!(apply.reason, "stale-generation");
        assert_eq!(apply.observed_availability(true), Availability::Stale);
        assert!(inventory
            .visible_sessions(AUTHORITY, &instance)
            .expect("rows")
            .is_empty());
    }
}
