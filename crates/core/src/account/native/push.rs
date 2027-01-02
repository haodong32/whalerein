//! Durable device push-registration journal.
//!
//! The desired registration and its Live Activity binding live in the same
//! `cloud-app-session` secret document as the pending remote sign-outs, so they
//! inherit the existing profile lock, durable-retry and identity-scoped
//! lifecycle instead of adding a second store.
//!
//! Every mutation re-reads and re-saves the whole account state under
//! `account.lock`. A Cloud round trip happens outside that lock; its result is
//! applied only when the journal revision it was computed from is still current,
//! so a newer user intent always wins over a stale response. A superseded
//! response still re-arms the current leg for one reconciling round trip,
//! because the older request may have landed on Cloud after the newer one.
//!
//! Two layers keep a foreground re-entry from turning its many identical push
//! projections into a burst of identical `PUT` requests:
//!
//! - Every write entry point first compares the journal with the requested
//!   intent and is a pure no-op (no write, no network) when the journal already
//!   records it. A still-pending identical intent is journaled as-is: the
//!   revision is not bumped, so a late settlement still matches it.
//! - [`AccountClient::flush_push_registration`] claims one process-wide in-flight
//!   owner per `(instance, account scope, device, journal revision)`. An
//!   identical waiter joins that owner's settlement instead of returning an
//!   interim pending snapshot. A *newer* intent is never queued behind an older
//!   round trip; it flushes concurrently and the revision/settlement
//!   reconciliation above still makes it win.
//!
//! Tokens never leave this module through a projection: [`PushRegistrationStatus`]
//! carries presence booleans and a truncated fingerprint only.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use zeroize::Zeroize;

use super::*;
use crate::api::{
    LiveActivityRegistrationInput, PushEnvironment, PushLiveActivityProjection, PushPlatform,
    PushPreferences, PushRegistrationInput, PushRegistrationProjection, PushRegistrationStatus,
};
use whalerein_cloud_account::push::{
    valid_bundle_id, valid_push_token, valid_route_key,
    LiveActivityRegistration as WireLiveActivity, PushEnvironment as WireEnvironment,
    PushPlatform as WirePlatform, PushPreferences as WirePrefs,
    PushRegistration as WireRegistration,
};

/// Upper bound on one background sync leg inside the durable retry.
const PUSH_SYNC_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound on how long a synchronous identity-reset journal clear waits
/// for `account.lock` before failing closed instead of saving a stale account
/// snapshot. Locked journal mutations and flush settlements hold the lock only
/// for one load/save pair, so this is reached only under pathological
/// contention.
const PUSH_STATE_CLEAR_LOCK_WAIT: Duration = Duration::from_secs(6);

/// Per-event switches persisted with the desired registration.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct StoredPreferences {
    #[serde(default)]
    alerts_enabled: bool,
    #[serde(default)]
    approvals_enabled: bool,
    #[serde(default)]
    completion_enabled: bool,
    #[serde(default)]
    live_activities_enabled: bool,
}

/// One desired push registration persisted before any Cloud request.
///
/// The token strings are cleared on drop; only the stored secret document ever
/// holds their plaintext beyond the dispatch that produced it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DesiredRegistration {
    platform: String,
    bundle_id: String,
    environment: String,
    device_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    push_to_start_token: Option<String>,
    #[serde(default)]
    preferences: StoredPreferences,
}

impl Drop for DesiredRegistration {
    fn drop(&mut self) {
        self.device_token.zeroize();
        if let Some(token) = self.push_to_start_token.as_mut() {
            token.zeroize();
        }
    }
}

impl DesiredRegistration {
    fn from_input(input: PushRegistrationInput) -> CoreResult<Self> {
        let Some(device_token) = input.device_token else {
            return Err(CoreError::InvalidInput(
                "a push registration requires a device token".into(),
            ));
        };
        if !valid_push_token(&device_token) {
            return Err(CoreError::InvalidInput(
                "device token is not lowercase hexadecimal".into(),
            ));
        }
        if !valid_bundle_id(&input.bundle_id) {
            return Err(CoreError::InvalidInput(
                "bundle id is not a valid reverse-DNS identifier".into(),
            ));
        }
        if input
            .push_to_start_token
            .as_deref()
            .is_some_and(|token| !valid_push_token(token))
        {
            return Err(CoreError::InvalidInput(
                "push-to-start token is not lowercase hexadecimal".into(),
            ));
        }
        Ok(Self {
            platform: input.platform.as_str().to_owned(),
            bundle_id: input.bundle_id,
            environment: input.environment.as_str().to_owned(),
            device_token,
            push_to_start_token: input.push_to_start_token,
            preferences: StoredPreferences {
                alerts_enabled: input.preferences.alerts_enabled,
                approvals_enabled: input.preferences.approvals_enabled,
                completion_enabled: input.preferences.completion_enabled,
                live_activities_enabled: input.preferences.live_activities_enabled,
            },
        })
    }

    fn wire(&self) -> CoreResult<WireRegistration> {
        let platform = PushPlatform::parse(&self.platform)
            .ok_or_else(|| CoreError::Internal("stored push platform is invalid".into()))?;
        let environment = PushEnvironment::parse(&self.environment)
            .ok_or_else(|| CoreError::Internal("stored APNs environment is invalid".into()))?;
        Ok(WireRegistration {
            platform: match platform {
                PushPlatform::Ios => WirePlatform::Ios,
                PushPlatform::Android => WirePlatform::Android,
            },
            bundle_id: self.bundle_id.clone(),
            apns_env: match environment {
                PushEnvironment::Sandbox => WireEnvironment::Sandbox,
                PushEnvironment::Production => WireEnvironment::Production,
            },
            device_token: self.device_token.clone(),
            push_to_start_token: self.push_to_start_token.clone(),
            preferences: WirePrefs {
                alerts_enabled: self.preferences.alerts_enabled,
                approvals_enabled: self.preferences.approvals_enabled,
                completion_enabled: self.preferences.completion_enabled,
                live_activities_enabled: self.preferences.live_activities_enabled,
            },
        })
    }
}

/// One desired focused Live Activity binding persisted before any Cloud request.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DesiredLiveActivity {
    host_id: String,
    route_key: String,
    activity_token: String,
    #[serde(default)]
    started_at_unix_ms: i64,
}

impl Drop for DesiredLiveActivity {
    fn drop(&mut self) {
        self.activity_token.zeroize();
    }
}

impl DesiredLiveActivity {
    fn from_input(input: LiveActivityRegistrationInput) -> CoreResult<Self> {
        let Some(activity_token) = input.activity_token else {
            return Err(CoreError::InvalidInput(
                "a Live Activity binding requires an activity token".into(),
            ));
        };
        if whalerein_proto::validate_id(whalerein_proto::IdKind::Host, &input.host_id).is_err() {
            return Err(CoreError::InvalidInput(
                "host id is not a valid identifier".into(),
            ));
        }
        if !valid_route_key(&input.route_key) {
            return Err(CoreError::InvalidInput(
                "route key is not 32 lowercase hexadecimal characters".into(),
            ));
        }
        if !valid_push_token(&activity_token) {
            return Err(CoreError::InvalidInput(
                "activity token is not lowercase hexadecimal".into(),
            ));
        }
        Ok(Self {
            host_id: input.host_id,
            route_key: input.route_key,
            activity_token,
            started_at_unix_ms: input.started_at_unix_ms,
        })
    }

    fn wire(&self) -> WireLiveActivity {
        WireLiveActivity {
            host_id: self.host_id.clone(),
            route_key: self.route_key.clone(),
            activity_token: self.activity_token.clone(),
            started_at_unix_ms: self.started_at_unix_ms,
        }
    }
}

/// Durable push journal stored inside the account secret document.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct PushState {
    /// Monotone journal revision guarding stale Cloud results.
    #[serde(default)]
    revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    registration: Option<DesiredRegistration>,
    #[serde(default)]
    registration_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live_activity: Option<DesiredLiveActivity>,
    #[serde(default)]
    live_activity_pending: bool,
    /// Durable "reconcile owed" marker for the alert-registration leg.
    ///
    /// Set when a newer alert intent is written while an older flush for the
    /// same profile/account/device is still in flight: that older request may
    /// still land on Cloud after the newer one. The marker stays set until the
    /// newest desired state has been re-asserted and no older claim remains, so
    /// a dropped or cancelled older future (process death) still heals on the
    /// next republish/retry/restart instead of reading as settled. Additive
    /// with a default so journals written by earlier builds remain readable.
    #[serde(default, skip_serializing_if = "is_false")]
    registration_reconcile: bool,
    /// Durable "reconcile owed" marker for the focused Live Activity leg.
    #[serde(default, skip_serializing_if = "is_false")]
    live_activity_reconcile: bool,
    /// Arming hold for the alert-leg reconcile debt: the newest journal
    /// revision whose write armed it. The first claim driving that revision is
    /// the *arming claim*. Its success cannot clear the debt because an older
    /// request observed at arming time may have been dropped without settling
    /// since then and can still land on Cloud; it only releases this hold. A
    /// later fresh claim (hold already absent) re-asserts the current intent
    /// and clears the debt once no older tracked claim remains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    registration_reconcile_hold: Option<u64>,
    /// Arming hold for the Live Activity-leg reconcile debt (see above).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live_activity_reconcile_hold: Option<u64>,
    /// Failure code of the alert-registration leg, cleared when a newer alert
    /// intent replaces it or the leg settles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    registration_error: Option<String>,
    /// Failure code of the Live Activity leg, independent of alert delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live_activity_error: Option<String>,
    /// Account scope (`issuer\nsubject\nworkspace`) the journal belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account_scope: Option<String>,
}

impl PushState {
    /// Reconcile the retained journal with a fresh App session.
    ///
    /// A registration confirmed under an earlier session cannot be assumed to
    /// still exist on Cloud: a workspace sign-out, account disable or session
    /// revocation purges the workspace's push rows while this installation is
    /// signed out. Mark every retained leg pending so the next flush
    /// re-establishes delivery with the new credential instead of projecting
    /// `registration_ready` for a row Cloud no longer has. A journal stamped
    /// for another account is dropped rather than replayed under this one.
    ///
    /// The revision is bumped even when a leg was already pending so a stale
    /// settlement computed under the previous session cannot clear it.
    pub(super) fn reconcile_after_sign_in(&mut self, next_scope: &str) {
        let previous_revision = self.revision;
        if self
            .account_scope
            .as_deref()
            .is_some_and(|scope| scope != next_scope)
        {
            self.clear();
            // Keep the revision monotone so an in-flight result computed from
            // the dropped journal can never match the re-stamped one.
            self.revision = previous_revision;
        }
        self.account_scope = Some(next_scope.to_owned());
        if !self.is_empty() {
            if self.registration.is_some()
                || self.registration_pending
                || self.registration_reconcile
            {
                self.registration_pending = true;
            }
            if self.live_activity.is_some()
                || self.live_activity_pending
                || self.live_activity_reconcile
            {
                self.live_activity_pending = true;
            }
        }
        // Re-stamping bumps the revision: any arming hold from the previous
        // session names a revision no claim can drive anymore. The fresh
        // post-sign-in flush is itself a re-assertion issued after the debt was
        // armed, so it may clear the debt once it succeeds.
        self.registration_reconcile_hold = None;
        self.live_activity_reconcile_hold = None;
        self.bump();
    }

    fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// Drop every desired leg while keeping the journal revision monotone.
    ///
    /// A cleared journal can be re-stamped for the same account later. If the
    /// revision restarted at zero, an in-flight round trip from before the
    /// clear could alias a new intent's revision and settle it. Callers that
    /// re-stamp a fresh scope can restore the saved revision before their own
    /// bump.
    pub(super) fn clear(&mut self) {
        let revision = self.revision.wrapping_add(1);
        *self = Self::default();
        self.revision = revision;
    }

    fn is_empty(&self) -> bool {
        self.registration.is_none()
            && !self.registration_pending
            && self.live_activity.is_none()
            && !self.live_activity_pending
            && !self.registration_reconcile
            && !self.live_activity_reconcile
            && self.registration_error.is_none()
            && self.live_activity_error.is_none()
    }

    /// Whether either leg still owes Cloud a round trip. A reconciliation owed
    /// after a supersession is pending work even though the newest intent may
    /// already have settled locally.
    fn has_pending_work(&self) -> bool {
        self.registration_pending
            || self.live_activity_pending
            || self.registration_reconcile
            || self.live_activity_reconcile
    }

    /// Whether the journal already records exactly this alert-registration
    /// intent for the given account scope and carries no error to clear.
    ///
    /// A clearing intent (`None`) additionally owns the documented local Live
    /// Activity cleanup, so it only matches when the sibling leg is already
    /// clear, settled and error-free; otherwise the call must still write to
    /// perform that cleanup.
    fn records_registration(&self, scope: &str, desired: Option<&DesiredRegistration>) -> bool {
        self.account_scope.as_deref() == Some(scope)
            && self.registration.as_ref() == desired
            && self.registration_error.is_none()
            && (desired.is_some()
                || (self.live_activity.is_none()
                    && !self.live_activity_pending
                    && self.live_activity_error.is_none()))
    }

    /// Whether the journal already records exactly this focused Live Activity
    /// intent for the given account scope and carries no error to clear.
    fn records_live_activity(&self, scope: &str, desired: Option<&DesiredLiveActivity>) -> bool {
        self.account_scope.as_deref() == Some(scope)
            && self.live_activity.as_ref() == desired
            && self.live_activity_error.is_none()
    }
}

/// Serde helper: omit the durable reconcile markers while they are clear so a
/// settled journal keeps the exact earlier serialized shape.
fn is_false(value: &bool) -> bool {
    !*value
}

/// One in-flight flush, keyed by the exact journal revision it is driving.
///
/// The runtime directory identifies the profile whose secret document owns the
/// journal, the scope names the account inside it, and the device selects the
/// Cloud row the round trip writes. The revision makes the claim a *duplicate*
/// filter rather than a queue: a newer intent (a different revision) never
/// waits for an older network round trip.
#[derive(Clone, PartialEq, Eq, Hash)]
struct FlushKey {
    runtime_dir: std::path::PathBuf,
    scope: String,
    device_id: String,
    revision: u64,
}

/// Process-wide owner/waiter table for flush claims.
///
/// The guard is a `std` mutex because the critical section only inserts or
/// removes one key and never awaits: holding a `tokio` mutex across the whole
/// network flush would serialize a newer intent behind an older round trip,
/// which is exactly the foreground latency this coalescing must avoid.
fn in_flight_flushes() -> &'static Mutex<HashMap<FlushKey, tokio::sync::watch::Sender<bool>>> {
    static IN_FLIGHT: OnceLock<Mutex<HashMap<FlushKey, tokio::sync::watch::Sender<bool>>>> =
        OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Releases one flush claim when the flushing scope ends (normally, on an early
/// return, or when the task is cancelled and the future is dropped).
struct FlushClaim(FlushKey);

impl Drop for FlushClaim {
    fn drop(&mut self) {
        let removed = {
            let mut in_flight = in_flight_flushes()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            in_flight.remove(&self.0)
        };
        if let Some(done) = removed {
            done.send_replace(true);
        }
    }
}

/// Content-free projection of one journal snapshot.
fn projection(state: &PushState) -> PushRegistrationStatus {
    let registration_ready = state.registration.is_some()
        && !state.registration_pending
        && state.registration_error.is_none();
    PushRegistrationStatus {
        registration: state
            .registration
            .as_ref()
            .map(|registration| PushRegistrationProjection {
                platform: registration.platform.clone(),
                bundle_id: registration.bundle_id.clone(),
                environment: registration.environment.clone(),
                has_device_token: !registration.device_token.is_empty(),
                has_push_to_start_token: registration
                    .push_to_start_token
                    .as_deref()
                    .is_some_and(|token| !token.is_empty()),
                device_token_fingerprint: token_fingerprint(&registration.device_token),
                preferences: PushPreferences {
                    alerts_enabled: registration.preferences.alerts_enabled,
                    approvals_enabled: registration.preferences.approvals_enabled,
                    completion_enabled: registration.preferences.completion_enabled,
                    live_activities_enabled: registration.preferences.live_activities_enabled,
                },
            }),
        sync_pending: state.has_pending_work(),
        last_error_code: state
            .registration_error
            .clone()
            .or_else(|| state.live_activity_error.clone()),
        live_activity: state
            .live_activity
            .as_ref()
            .map(|binding| PushLiveActivityProjection {
                host_id: binding.host_id.clone(),
                route_key: binding.route_key.clone(),
                has_activity_token: !binding.activity_token.is_empty(),
                started_at_unix_ms: binding.started_at_unix_ms,
            }),
        registration_ready,
    }
}

/// Truncated, non-reversible token fingerprint for support correlation.
fn token_fingerprint(token: &str) -> String {
    crate::util::sha256_hex(token.as_bytes())[..8].to_owned()
}

/// Account scope identity the journal belongs to.
pub(super) fn scope_key(session: &Session) -> String {
    account_scope(&session.verified)
}

/// Account scope identity of one verified account binding.
pub(super) fn account_scope(account: &SignedInAccount) -> String {
    format!(
        "{}\n{}\n{}",
        account.account.issuer, account.account.subject, account.workspace.id
    )
}

/// Outcome of applying one Cloud push round trip to the durable journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Settlement {
    /// The round trip was applied, was for an already-settled revision, or the
    /// journal no longer belongs to the account that issued it.
    Done,
    /// A newer intent superseded the round trip. Its payload may still have
    /// landed on Cloud after the newer request, so the caller re-asserts the
    /// current desired state before returning.
    Reconcile,
}

/// Identity of the flush claim that drove one settlement attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SettlementClaim {
    /// Journal revision this flush originally claimed (fixed for the whole
    /// flush, even when a `Reconcile` loop re-sends at newer revisions).
    revision: u64,
    /// Whether this claim was the first to drive the revision that armed the
    /// leg's reconcile debt. Its own success must keep the debt.
    arms_reconcile: bool,
}

impl AccountClient {
    /// Read the persisted registration projection without any network call.
    ///
    /// `registration_ready` requires an active, non-expired Cloud App session
    /// matching the journal's account scope so shells never suppress local
    /// fallback notifications after a session expires or is invalidated.
    pub(crate) fn push_status(&self) -> CoreResult<PushRegistrationStatus> {
        let state = load_state(&self.secrets)?;
        let mut status = projection(&state.push);
        let session_matches = match self.push_credential()? {
            Some((_, scope)) => state.push.account_scope.as_deref() == Some(scope.as_str()),
            None => false,
        };
        if !session_matches {
            status.registration_ready = false;
        } else if state.push.registration_reconcile && !self.reconcile_is_attended(&state.push) {
            // The older round trip that forced this reconciliation was
            // dropped without settling (task cancellation or process death):
            // no in-memory callback remains to re-assert the newest state, so
            // readiness must not suppress the local fallback notification
            // while the durable journal still owes Cloud that reconciliation.
            status.registration_ready = false;
        }
        Ok(status)
    }

    /// Whether an older in-flight flush claim for this profile and account is
    /// still tracked for the journal's current revision. While one is alive
    /// its settlement callback owns the reconciliation (and may still land
    /// last on Cloud); once it is gone the durable marker alone is the signal.
    fn reconcile_is_attended(&self, journal: &PushState) -> bool {
        let Some(scope) = journal.account_scope.as_deref() else {
            return false;
        };
        let runtime_dir = self.instance.runtime_dir();
        in_flight_flushes()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .any(|key| {
                key.runtime_dir == runtime_dir
                    && key.scope == scope
                    && key.revision < journal.revision
            })
    }

    /// Whether a newer write for this profile/account/device supersedes an
    /// older flush that is still in flight. The older request may land on
    /// Cloud after the newer one, so the written leg owes a reconciliation.
    fn older_flush_in_flight(&self, scope: &str, device_id: &str, revision: u64) -> bool {
        let runtime_dir = self.instance.runtime_dir();
        in_flight_flushes()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .any(|key| {
                key.runtime_dir == runtime_dir
                    && key.scope == scope
                    && key.device_id == device_id
                    && key.revision < revision
            })
    }

    /// Whether an older in-flight flush claim for this profile/account remains
    /// besides the claim that performed the settlement itself. A reconciliation
    /// marker may only be cleared once no such older claim can still overwrite
    /// Cloud with the superseded payload.
    fn older_claim_remains(
        &self,
        scope: &str,
        journal_revision: u64,
        own_claim_revision: Option<u64>,
    ) -> bool {
        let runtime_dir = self.instance.runtime_dir();
        in_flight_flushes()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .any(|key| {
                key.runtime_dir == runtime_dir
                    && key.scope == scope
                    && key.revision < journal_revision
                    && Some(key.revision) != own_claim_revision
            })
    }

    /// The retained App-session credential plus the account scope it belongs
    /// to, or `None` when there is no usable session.
    fn push_credential(&self) -> CoreResult<Option<(String, String)>> {
        let state = load_state(&self.secrets)?;
        let Some(session) = state.active else {
            return Ok(None);
        };
        if session.expires <= unix_now() || session.proof_key.is_empty() {
            return Ok(None);
        }
        verify_bound_scope(&self.instance, &session.verified)?;
        Ok(Some((session.credential.clone(), scope_key(&session))))
    }

    /// Resolve the push credential for a write that would otherwise treat the
    /// installation as signed out.
    ///
    /// A cached `expires` that passed is only a hint: Cloud's sliding renewal
    /// may already have extended the session through a native call that did
    /// not return the new expiry (ADR 0002). When a proof-bearing row is still
    /// retained, attempt one authoritative `/me` recovery before giving up, so
    /// a pending registration or a fresh desired state is not stranded or
    /// dropped on a stale local timestamp. A 401 discards the row and yields
    /// `None` exactly like a genuinely ended session.
    async fn authoritative_push_credential(&self) -> CoreResult<Option<(String, String)>> {
        if let Some(credential) = self.push_credential()? {
            return Ok(Some(credential));
        }
        if !AccountClient::local_session_state(&self.instance, &self.secrets)?.is_stale() {
            return Ok(None);
        }
        let _ = self.status().await;
        self.push_credential()
    }

    /// Persist one desired registration (or its removal) and try to sync it.
    ///
    /// Without a usable Cloud App session, storing a token is a safe no-op
    /// (nothing is attributed or sent), while an explicit removal (`None`)
    /// clears any retained local token so a subsequent sign-in cannot re-upload
    /// a token after OS permission denial or user opt-out.
    ///
    /// Strictly idempotent: re-asserting the intent the journal already records
    /// for this account writes nothing and opens no round trip (an identical
    /// flush still in flight is coalesced), so the several projections a
    /// foreground re-entry produces cost no bandwidth.
    pub(crate) async fn set_push_registration(
        &self,
        device_id: &str,
        input: Option<PushRegistrationInput>,
    ) -> CoreResult<PushRegistrationStatus> {
        // Registration intent must attempt one authoritative recovery for a
        // stale retained session before concluding the app is signed out. An
        // explicit opt-out stays a safe local clear (the DELETE remains queued
        // for the next sign-in/retry) and therefore opens no `/me` round trip.
        let credential = if input.is_some() {
            self.authoritative_push_credential().await?
        } else {
            self.push_credential()?
        };
        let Some((_, scope)) = credential else {
            if input.is_none() {
                self.mutate_push(|push| {
                    let had_state = push.registration.is_some()
                        || push.live_activity.is_some()
                        || push.registration_pending
                        || push.live_activity_pending
                        || push.registration_reconcile
                        || push.live_activity_reconcile;
                    if push.account_scope.is_some() && had_state {
                        push.registration = None;
                        push.registration_pending = true;
                        push.registration_error = None;
                        push.live_activity = None;
                        push.live_activity_pending = false;
                        push.live_activity_error = None;
                        push.bump();
                    } else if had_state || !push.is_empty() || push.account_scope.is_some() {
                        let previous_revision = push.revision;
                        push.clear();
                        push.revision = previous_revision;
                        push.bump();
                    }
                })
                .await?;
            }
            return self.push_status();
        };
        let desired = input.map(DesiredRegistration::from_input).transpose()?;
        // Strict idempotency: iOS foreground re-entry fires many identical
        // projections of the same retained token. The comparison and the write
        // run under the same profile lock, so two concurrent identical sets
        // cannot both observe the pre-write journal and each bump the revision
        // (which would make both flush and re-send the same PUT). Writing the
        // intent again would also invalidate the settlement of the identical
        // round trip in flight and make it re-send, so a journal that already
        // records this intent is left untouched; a pending one is re-flushed
        // under the in-flight coalescing below.
        let wrote = self
            .mutate_push_idempotent(|push| {
                if push.records_registration(&scope, desired.as_ref()) {
                    return false;
                }
                if push.account_scope.as_deref() != Some(scope.as_str()) {
                    let previous_revision = push.revision;
                    push.clear();
                    push.revision = previous_revision;
                }
                push.account_scope = Some(scope.clone());
                let clearing = desired.is_none();
                // A previous intent that is still pending may be an in-flight
                // request whose future was dropped before settling (its claim
                // is already gone, so the registry cannot see it). Dropping
                // its desired state below must not lose that hazard.
                let older_registration =
                    push.registration_pending && push.registration.as_ref() != desired.as_ref();
                let older_live_activity =
                    push.live_activity_pending && push.live_activity.is_some();
                push.registration = desired;
                push.registration_pending = true;
                push.registration_error = None;
                if clearing {
                    push.live_activity = None;
                    push.live_activity_pending = false;
                    push.live_activity_error = None;
                }
                push.bump();
                // A newer alert intent written while an older flush is still
                // in flight may land on Cloud first and be overwritten by that
                // older request afterwards. Remember the debt durably; the
                // older claim's settlement or a later republish/retry clears
                // it by re-asserting this newest desired state.
                let newer_revision = push.revision;
                let older_claim = self.older_flush_in_flight(&scope, device_id, newer_revision);
                if older_claim || older_registration {
                    push.registration_reconcile = true;
                    push.registration_reconcile_hold = Some(newer_revision);
                } else if push.registration_reconcile {
                    // This write supersedes the earlier arming write without
                    // arming anew; its own claim is a fresh re-assertion and
                    // may clear the debt once it succeeds.
                    push.registration_reconcile_hold = None;
                }
                if clearing && (older_claim || older_live_activity) {
                    // Clearing the alert leg also dropped the sibling binding
                    // locally and relies on the push-token DELETE to remove it
                    // on Cloud; an older in-flight request could still
                    // re-create it after that DELETE.
                    push.live_activity_reconcile = true;
                    push.live_activity_reconcile_hold = Some(newer_revision);
                } else if clearing && push.live_activity_reconcile {
                    push.live_activity_reconcile_hold = None;
                }
                true
            })
            .await?;
        if !wrote {
            let pending = {
                let push = load_state(&self.secrets)?.push;
                push.has_pending_work()
            };
            return if pending {
                self.flush_push_registration(device_id).await
            } else {
                self.push_status()
            };
        }
        self.flush_push_registration(device_id).await
    }

    /// Persist a Live Activity binding or unbind it, then try to sync.
    ///
    /// `binding: None` unbinds the device's focused activity. Without a usable
    /// Cloud App session, setting a binding is a safe no-op while `None` clears
    /// any retained local Live Activity binding.
    ///
    /// Idempotent under the same rule as [`Self::set_push_registration`].
    pub(crate) async fn set_live_activity_registration(
        &self,
        device_id: &str,
        session_scope: &str,
        input: Option<LiveActivityRegistrationInput>,
    ) -> CoreResult<PushRegistrationStatus> {
        let _ = session_scope;
        let credential = if input.is_some() {
            self.authoritative_push_credential().await?
        } else {
            self.push_credential()?
        };
        let Some((_, scope)) = credential else {
            if input.is_none() {
                self.mutate_push(|push| {
                    let had_live_activity = push.live_activity.is_some()
                        || push.live_activity_pending
                        || push.live_activity_reconcile;
                    if push.account_scope.is_some() && had_live_activity {
                        push.live_activity = None;
                        push.live_activity_pending = true;
                        push.live_activity_error = None;
                        push.bump();
                    } else if had_live_activity || push.live_activity_error.is_some() {
                        push.live_activity = None;
                        push.live_activity_pending = false;
                        push.live_activity_error = None;
                        push.live_activity_reconcile = false;
                        push.bump();
                    }
                })
                .await?;
            }
            return self.push_status();
        };
        let desired = input.map(DesiredLiveActivity::from_input).transpose()?;
        // The focused-binding leg has the same strict idempotency contract as
        // the alert leg, including the same lock-scoped comparison.
        let wrote = self
            .mutate_push_idempotent(|push| {
                if push.records_live_activity(&scope, desired.as_ref()) {
                    return false;
                }
                if push.account_scope.as_deref() != Some(scope.as_str()) {
                    let previous_revision = push.revision;
                    push.clear();
                    push.revision = previous_revision;
                }
                push.account_scope = Some(scope.clone());
                // A still-pending previous Live Activity intent may be an
                // in-flight request whose future was dropped before settling
                // (already absent from the claim registry).
                let older_live_activity =
                    push.live_activity_pending && push.live_activity.as_ref() != desired.as_ref();
                push.live_activity = desired;
                push.live_activity_pending = true;
                push.live_activity_error = None;
                push.bump();
                // Same supersession hazard as the alert leg: a newer binding
                // written while an older bind/unbind is still in flight may be
                // overwritten by that older request landing last.
                let newer_revision = push.revision;
                if self.older_flush_in_flight(&scope, device_id, newer_revision)
                    || older_live_activity
                {
                    push.live_activity_reconcile = true;
                    push.live_activity_reconcile_hold = Some(newer_revision);
                } else if push.live_activity_reconcile {
                    push.live_activity_reconcile_hold = None;
                }
                true
            })
            .await?;
        if !wrote {
            let pending = {
                let push = load_state(&self.secrets)?.push;
                push.has_pending_work()
            };
            return if pending {
                self.flush_push_registration(device_id).await
            } else {
                self.push_status()
            };
        }
        self.flush_push_registration(device_id).await
    }

    /// Retry every pending journal leg. Idempotent and safe to call repeatedly.
    pub(crate) async fn retry_push_registration(
        &self,
        device_id: &str,
    ) -> CoreResult<PushRegistrationStatus> {
        let pending = {
            let push = load_state(&self.secrets)?.push;
            push.has_pending_work()
        };
        if !pending {
            return self.push_status();
        }
        self.flush_push_registration(device_id).await
    }

    /// Best-effort remote cleanup before the identity that owned the
    /// registration goes away, followed by dropping the local journal.
    ///
    /// A transport failure never blocks the identity transition: Cloud also
    /// clears the row when the device installation is revoked, and a stale row
    /// is bounded by APNs rejecting an unknown token.
    pub(crate) async fn cleanup_push_registration(
        &self,
        device_id: Option<&str>,
    ) -> CoreResult<()> {
        if load_state(&self.secrets)?.push.is_empty() {
            return Ok(());
        }
        if let Some(device_id) = device_id {
            if let Ok(Some((credential, _))) = self.push_credential() {
                if let Ok(api) = self.account_api() {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        api.delete_push_token(&credential, device_id),
                    )
                    .await;
                }
            }
        }
        self.clear_push_state_local().await
    }

    /// Drop the local journal under the profile lock without any network call.
    pub(crate) async fn clear_push_state_local(&self) -> CoreResult<()> {
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        if state.push.is_empty() && state.push.account_scope.is_none() {
            return Ok(());
        }
        state.push.clear();
        self.save(&state)
    }

    /// Clear the focused Live Activity binding when its Host is removed.
    ///
    /// The Host match and the clear run inside one `account.lock` critical
    /// section. Reading the journal outside the lock and then clearing
    /// unconditionally would drop (and send the DELETE for) a binding that a
    /// concurrent focus switch installed for another Host between the read and
    /// the write.
    ///
    /// Like the set paths, the clear arms the durable reconcile debt when an
    /// older in-flight Live Activity request for the removed Host may still
    /// land on Cloud after this clear's DELETE: either a tracked older claim
    /// or a still-pending binding whose flush future was dropped before it
    /// settled. Otherwise that late PUT would re-create the removed Host's
    /// binding while the journal says None + settled and re-issuing the clear
    /// would be a no-op.
    pub(crate) async fn clear_live_activity_for_host(
        &self,
        device_id: &str,
        host_id: &str,
    ) -> CoreResult<PushRegistrationStatus> {
        let wrote = self
            .mutate_push_idempotent(|push| {
                let matching = push
                    .live_activity
                    .as_ref()
                    .is_some_and(|binding| binding.host_id == host_id);
                if !matching {
                    return false;
                }
                // A pending binding may be an in-flight PUT whose future was
                // dropped without settling (its claim is already absent).
                let older_pending_bind = push.live_activity_pending;
                let scope = push.account_scope.clone();
                push.live_activity = None;
                push.live_activity_pending = true;
                push.live_activity_error = None;
                push.bump();
                let newer_revision = push.revision;
                let older_claim = scope.as_deref().is_some_and(|scope| {
                    self.older_flush_in_flight(scope, device_id, newer_revision)
                });
                if older_claim || older_pending_bind {
                    push.live_activity_reconcile = true;
                    push.live_activity_reconcile_hold = Some(newer_revision);
                } else if push.live_activity_reconcile {
                    push.live_activity_reconcile_hold = None;
                }
                true
            })
            .await?;
        if !wrote {
            // Re-issuing the same Host-removal clear while the debt is still
            // owed must re-assert the unbind rather than be a pure no-op.
            let pending = load_state(&self.secrets)?.push.has_pending_work();
            return if pending {
                self.flush_push_registration(device_id).await
            } else {
                self.push_status()
            };
        }
        self.flush_push_registration(device_id).await
    }

    /// Mutate the journal under the profile lock and persist it.
    async fn mutate_push(&self, mutate: impl FnOnce(&mut PushState)) -> CoreResult<()> {
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        mutate(&mut state.push);
        self.save(&state)
    }

    /// Mutate the journal under the profile lock unless `mutate` reports that
    /// the requested intent is already recorded.
    ///
    /// The comparison and the write run inside one `account.lock` critical
    /// section, so concurrent identical callers cannot both observe the
    /// pre-write journal and each bump the revision. A caller that finds the
    /// intent recorded performs no write; the closure returns `false` to say so
    /// and the caller decides whether an in-flight round trip still needs to be
    /// coalesced. Returns `true` when this call wrote the journal.
    async fn mutate_push_idempotent(
        &self,
        mutate: impl FnOnce(&mut PushState) -> bool,
    ) -> CoreResult<bool> {
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        if !mutate(&mut state.push) {
            return Ok(false);
        }
        self.save(&state)?;
        Ok(true)
    }

    /// Claim the process-wide in-flight marker for one flush revision.
    ///
    /// Returns `None` when an identical flush (same profile, account scope,
    /// device and journal revision) already owns the marker. Lock ordering is
    /// fixed: this only ever takes the registry mutex, never `account.lock`, and
    /// it releases it before the flush takes `account.lock`, so the order is
    /// always registry → `account.lock` and never the reverse. The returned
    /// guard is not a lock: it holds no mutex for the duration of the flush and
    /// only removes its own key when it ends.
    fn claim_flush(&self, scope: &str, device_id: &str, revision: u64) -> Option<FlushClaim> {
        let key = FlushKey {
            runtime_dir: self.instance.runtime_dir(),
            scope: scope.to_owned(),
            device_id: device_id.to_owned(),
            revision,
        };
        let mut in_flight = in_flight_flushes()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if in_flight.contains_key(&key) {
            return None;
        }
        in_flight.insert(key.clone(), tokio::sync::watch::channel(false).0);
        Some(FlushClaim(key))
    }

    fn flush_waiter(
        &self,
        scope: &str,
        device_id: &str,
        revision: u64,
    ) -> Option<tokio::sync::watch::Receiver<bool>> {
        let key = FlushKey {
            runtime_dir: self.instance.runtime_dir(),
            scope: scope.to_owned(),
            device_id: device_id.to_owned(),
            revision,
        };
        in_flight_flushes()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .map(tokio::sync::watch::Sender::subscribe)
    }

    /// Reconcile every pending leg with the Cloud push gateway.
    ///
    /// The pending re-check and the claim are one synchronous step (no await
    /// between them), and each leg loop re-reads the journal after claiming and
    /// performs no request once its leg is no longer pending. A duplicate that
    /// only arrived to observe a settlement therefore never touches the
    /// network.
    async fn flush_push_registration(&self, device_id: &str) -> CoreResult<PushRegistrationStatus> {
        let Some((_credential, scope)) = self.authoritative_push_credential().await? else {
            return self.push_status();
        };
        let journal = load_state(&self.secrets)?.push;
        if journal.has_pending_work() && journal.account_scope.as_deref() != Some(scope.as_str()) {
            // The journal belongs to another account; drop it instead of
            // applying it under the wrong workspace.
            self.clear_push_state_local().await?;
            return self.push_status();
        }
        if !journal.has_pending_work() {
            // Nothing to reconcile: a duplicate call that lost the race to the
            // flush that settled this intent performs no network I/O.
            return self.push_status();
        }
        // In-flight coalescing, keyed by the exact journal revision this call
        // would drive. A duplicate of an identical intent already in flight
        // returns the current projection; a different (newer) intent gets its
        // own claim and flushes concurrently instead of waiting here.
        let Some(_claim) = self.claim_flush(&scope, device_id, journal.revision) else {
            if let Some(mut settled) = self.flush_waiter(&scope, device_id, journal.revision) {
                let _ = settled.wait_for(|done| *done).await;
            }
            return self.push_status();
        };
        let claim_revision = _claim.0.revision;
        // Any claim at or above the revision that armed a leg's reconcile debt
        // releases that hold on its own success (keeping the debt for one fresh
        // re-assertion). Using `<=` prevents a sibling leg's `push.bump()` from
        // stranding `*_reconcile_hold` below `claim_revision` forever.
        let arming_registration = journal.registration_reconcile
            && journal
                .registration_reconcile_hold
                .is_some_and(|hold| hold <= claim_revision);
        let arming_live_activity = journal.live_activity_reconcile
            && journal
                .live_activity_reconcile_hold
                .is_some_and(|hold| hold <= claim_revision);
        let api = self.account_api()?;
        // Alert-registration leg. A superseded round trip can land on Cloud
        // after the newer one; settling it re-arms the current revision and
        // this loop re-asserts the newest desired state. Reload the active
        // session credential on each iteration so a re-sign-in or refresh for
        // the same account never re-sends with a revoked token.
        while let Some((current_credential, current_scope)) = self.push_credential()? {
            if current_scope != scope {
                break;
            }
            let journal = load_state(&self.secrets)?.push;
            if journal.account_scope.as_deref() != Some(scope.as_str()) {
                break;
            }
            // A reconcile-only leg (newest intent already settled locally,
            // older request abandoned) still owes one re-asserting round trip.
            // While an older claim besides ours is alive its settlement owns
            // that reconciliation, so this flush must not spin re-sending.
            if !journal.registration_pending
                && (!journal.registration_reconcile
                    || self.older_claim_remains(&scope, journal.revision, Some(claim_revision)))
            {
                break;
            }
            let revision = journal.revision;
            let result = match journal.registration.clone() {
                Some(desired) => {
                    let wire = desired.wire()?;
                    tokio::time::timeout(
                        PUSH_SYNC_TIMEOUT,
                        api.put_push_token(&current_credential, device_id, &wire),
                    )
                    .await
                    .unwrap_or(Err(AccountError::Timeout))
                }
                None => tokio::time::timeout(
                    PUSH_SYNC_TIMEOUT,
                    api.delete_push_token(&current_credential, device_id),
                )
                .await
                .unwrap_or(Err(AccountError::Timeout)),
            };
            match self
                .settle_registration(
                    Some(SettlementClaim {
                        revision: claim_revision,
                        arms_reconcile: arming_registration,
                    }),
                    revision,
                    &scope,
                    result,
                )
                .await?
            {
                Settlement::Done => break,
                Settlement::Reconcile => continue,
            }
        }

        // Focused Live Activity leg, with the same ordering guarantee.
        while let Some((current_credential, current_scope)) = self.push_credential()? {
            if current_scope != scope {
                break;
            }
            let journal = load_state(&self.secrets)?.push;
            if journal.account_scope.as_deref() != Some(scope.as_str()) {
                break;
            }
            if !journal.live_activity_pending
                && (!journal.live_activity_reconcile
                    || self.older_claim_remains(&scope, journal.revision, Some(claim_revision)))
            {
                break;
            }
            let revision = journal.revision;
            let result = match journal.live_activity.clone() {
                Some(binding) => {
                    let wire = binding.wire();
                    tokio::time::timeout(
                        PUSH_SYNC_TIMEOUT,
                        api.put_live_activity(&current_credential, device_id, &wire),
                    )
                    .await
                    .unwrap_or(Err(AccountError::Timeout))
                }
                None => tokio::time::timeout(
                    PUSH_SYNC_TIMEOUT,
                    api.delete_live_activity(&current_credential, device_id),
                )
                .await
                .unwrap_or(Err(AccountError::Timeout)),
            };
            match self
                .settle_live_activity(
                    Some(SettlementClaim {
                        revision: claim_revision,
                        arms_reconcile: arming_live_activity,
                    }),
                    revision,
                    &scope,
                    result,
                )
                .await?
            {
                Settlement::Done => break,
                Settlement::Reconcile => continue,
            }
        }

        self.push_status()
    }

    /// Apply one push-registration result to the journal revision it was
    /// computed from.
    ///
    /// A result computed from a superseded revision never settles the current
    /// intent. The older request may still have landed on Cloud after the
    /// newer one, so the current alert leg is re-armed and the caller
    /// re-asserts the newest desired state. The durable reconcile marker is
    /// only cleared once this settlement's own claim is the last older one
    /// left, so an abandoned older future keeps the debt across restarts. A
    /// journal dropped or re-stamped for another account is never re-armed
    /// from an old round trip.
    async fn settle_registration(
        &self,
        claim: Option<SettlementClaim>,
        revision: u64,
        scope: &str,
        result: Result<(), AccountError>,
    ) -> CoreResult<Settlement> {
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        if state.push.account_scope.as_deref() != Some(scope) {
            return Ok(Settlement::Done);
        }
        if state.push.revision != revision {
            state.push.registration_pending = true;
            self.save(&state)?;
            return Ok(Settlement::Reconcile);
        }
        if !state.push.registration_pending && !state.push.registration_reconcile {
            return Ok(Settlement::Done);
        }
        match result {
            Ok(()) => {
                state.push.registration_pending = false;
                state.push.registration_error = None;
                if !state.push.registration_reconcile {
                    state.push.registration_reconcile_hold = None;
                } else if claim.is_some_and(|claim| claim.arms_reconcile) {
                    // This claim carried the write that armed the debt. An
                    // older request observed at that write may have been
                    // dropped without settling since (its claim is gone) and
                    // can still land on Cloud after this success. Keep the
                    // debt and release only the arming hold so a later fresh
                    // re-assertion can clear it.
                    state.push.registration_reconcile_hold = None;
                } else if state.push.registration_reconcile_hold.is_none()
                    && !self.older_claim_remains(
                        scope,
                        state.push.revision,
                        claim.map(|claim| claim.revision),
                    )
                {
                    state.push.registration_reconcile = false;
                    state.push.registration_reconcile_hold = None;
                }
            }
            Err(
                error @ (AccountError::Timeout
                | AccountError::Unavailable
                | AccountError::DeviceNotRegistered),
            ) => {
                state.push.registration_error = Some(sync_error_code(&error).to_owned());
            }
            Err(error @ (AccountError::Unauthorized | AccountError::SessionExpired)) => {
                // Keep the desired state so a fresh sign-in can flush it; the
                // shell still reports that remote delivery is not ready.
                state.push.registration_error = Some(sync_error_code(&error).to_owned());
            }
            Err(error @ (AccountError::NotFound | AccountError::InvalidInput(_))) => {
                // A definitive rejection can never converge by replaying it.
                state.push.registration = None;
                state.push.registration_pending = false;
                state.push.registration_reconcile = false;
                state.push.registration_reconcile_hold = None;
                state.push.registration_error = Some(sync_error_code(&error).to_owned());
            }
            Err(error @ AccountError::Protocol) => {
                state.push.registration_pending = false;
                state.push.registration_reconcile = false;
                state.push.registration_reconcile_hold = None;
                state.push.registration_error = Some(sync_error_code(&error).to_owned());
            }
        }
        self.save(&state)?;
        Ok(Settlement::Done)
    }

    /// Apply one Live Activity result to the journal revision it was computed
    /// from, re-arming a superseded leg for reconciliation like the alert leg.
    async fn settle_live_activity(
        &self,
        claim: Option<SettlementClaim>,
        revision: u64,
        scope: &str,
        result: Result<(), AccountError>,
    ) -> CoreResult<Settlement> {
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        if state.push.account_scope.as_deref() != Some(scope) {
            return Ok(Settlement::Done);
        }
        if state.push.revision != revision {
            state.push.live_activity_pending = true;
            self.save(&state)?;
            return Ok(Settlement::Reconcile);
        }
        if !state.push.live_activity_pending && !state.push.live_activity_reconcile {
            return Ok(Settlement::Done);
        }
        match result {
            Ok(()) => {
                state.push.live_activity_pending = false;
                state.push.live_activity_error = None;
                if !state.push.live_activity_reconcile {
                    state.push.live_activity_reconcile_hold = None;
                } else if claim.is_some_and(|claim| claim.arms_reconcile) {
                    // Arming claim: the older request it superseded may have
                    // been dropped without settling and can still land last.
                    // Keep the debt; release only the hold.
                    state.push.live_activity_reconcile_hold = None;
                } else if state.push.live_activity_reconcile_hold.is_none()
                    && !self.older_claim_remains(
                        scope,
                        state.push.revision,
                        claim.map(|claim| claim.revision),
                    )
                {
                    state.push.live_activity_reconcile = false;
                    state.push.live_activity_reconcile_hold = None;
                }
            }
            Err(
                error @ (AccountError::Timeout
                | AccountError::Unavailable
                | AccountError::DeviceNotRegistered),
            ) => {
                state.push.live_activity_error = Some(sync_error_code(&error).to_owned());
            }
            Err(error @ (AccountError::Unauthorized | AccountError::SessionExpired)) => {
                state.push.live_activity_error = Some(sync_error_code(&error).to_owned());
            }
            Err(error @ (AccountError::NotFound | AccountError::InvalidInput(_))) => {
                state.push.live_activity = None;
                state.push.live_activity_pending = false;
                state.push.live_activity_reconcile = false;
                state.push.live_activity_reconcile_hold = None;
                state.push.live_activity_error = Some(sync_error_code(&error).to_owned());
            }
            Err(error @ AccountError::Protocol) => {
                state.push.live_activity_pending = false;
                state.push.live_activity_reconcile = false;
                state.push.live_activity_reconcile_hold = None;
                state.push.live_activity_error = Some(sync_error_code(&error).to_owned());
            }
        }
        self.save(&state)?;
        Ok(Settlement::Done)
    }
}

/// Content-free code for one failed sync leg.
fn sync_error_code(error: &AccountError) -> &'static str {
    match error {
        AccountError::Unauthorized | AccountError::SessionExpired => "authentication_required",
        AccountError::Timeout => "timeout",
        AccountError::Protocol => "protocol",
        AccountError::NotFound => "rejected",
        AccountError::DeviceNotRegistered => "device_not_registered",
        AccountError::InvalidInput(_) => "rejected",
        AccountError::Unavailable => "unavailable",
    }
}

/// Bounded blocking acquisition of the account journal lock for synchronous
/// identity-reset paths. Returns `None` when the lock stays unavailable, so
/// callers fail closed instead of writing a whole-account snapshot unlocked.
fn try_lock_push_state_for(instance: &Instance, wait: Duration) -> Option<ProfileLock> {
    let directory = instance.runtime_dir();
    let deadline = Instant::now() + wait;
    loop {
        match ProfileLock::try_acquire(&directory, "account.lock") {
            Ok(lock) => return Some(lock),
            Err(error) if retryable_admission_error(&error) => {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
}

/// Drop the persisted push journal for an identity that is being forgotten.
///
/// `forget`/`revoke` are synchronous; the remote row is cleared by the Cloud
/// device-revocation path, so this only removes the local journal. The lock is
/// held across the load/clear/save so an in-flight flush settlement that read
/// the journal before this clear cannot save its stale snapshot afterwards
/// (journal resurrection) and this whole-state save cannot overwrite a
/// concurrent locked save. When the lock stays unavailable the clear fails
/// closed and leaves the journal untouched for the caller's retry.
pub(crate) fn clear_push_state_now(
    instance: Option<&Arc<Instance>>,
    secrets: &Arc<dyn SecretStore>,
) -> CoreResult<()> {
    let Some(instance) = instance else {
        return Ok(());
    };
    let Some(_lock) = try_lock_push_state_for(instance, PUSH_STATE_CLEAR_LOCK_WAIT) else {
        return Err(CoreError::Conflict(
            "account state is busy; push state was not cleared".into(),
        ));
    };
    let mut state = load_state(secrets)?;
    if state.push.is_empty() && state.push.account_scope.is_none() {
        return Ok(());
    }
    state.push.clear();
    let bytes = Zeroizing::new(
        serde_json::to_vec(&state)
            .map_err(|_| CoreError::Internal("could not encode account state".into()))?,
    );
    secrets.save(ACCOUNT_SESSION, &bytes)?;
    Ok(())
}

#[cfg(test)]
#[path = "push_tests.rs"]
mod tests;
