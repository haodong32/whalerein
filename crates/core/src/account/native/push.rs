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
        let Some((_, scope)) = self.push_credential()? else {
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
        let Some((_, scope)) = self.push_credential()? else {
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
        self.clear_push_state_local()
    }

    /// Drop the local journal under the profile lock without any network call.
    pub(crate) fn clear_push_state_local(&self) -> CoreResult<()> {
        let _lock = self.lock_push_state_sync()?;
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
        let Some((_credential, scope)) = self.push_credential()? else {
            return self.push_status();
        };
        let journal = load_state(&self.secrets)?.push;
        if journal.has_pending_work() && journal.account_scope.as_deref() != Some(scope.as_str()) {
            // The journal belongs to another account; drop it instead of
            // applying it under the wrong workspace.
            self.clear_push_state_local()?;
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
        // The first claim driving the revision whose write armed a leg's
        // reconcile debt is that leg's *arming claim*: its own success keeps
        // the debt (see `SettlementClaim`). Hold markers were read from the
        // same journal snapshot the claim revision came from.
        let arming_registration = journal.registration_reconcile
            && journal.registration_reconcile_hold == Some(claim_revision);
        let arming_live_activity = journal.live_activity_reconcile
            && journal.live_activity_reconcile_hold == Some(claim_revision);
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
            Err(error @ (AccountError::Timeout | AccountError::Unavailable)) => {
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
            Err(error @ (AccountError::Timeout | AccountError::Unavailable)) => {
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

    /// Synchronous journal lock for identity-reset paths that are not async
    /// (forget/revoke are already holding the profile locks). Fails closed
    /// when the lock cannot be acquired within the bounded wait rather than
    /// saving a cleared snapshot without serialization.
    fn lock_push_state_sync(&self) -> CoreResult<ProfileLock> {
        try_lock_push_state_for(&self.instance, PUSH_STATE_CLEAR_LOCK_WAIT).ok_or_else(|| {
            CoreError::Conflict("account state is busy; push state was not cleared".into())
        })
    }
}

/// Content-free code for one failed sync leg.
fn sync_error_code(error: &AccountError) -> &'static str {
    match error {
        AccountError::Unauthorized | AccountError::SessionExpired => "authentication_required",
        AccountError::Timeout => "timeout",
        AccountError::Protocol => "protocol",
        AccountError::NotFound => "rejected",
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
mod tests {
    use super::*;
    use crate::api::test_support::{MockResponse, MockServer};
    use crate::api::{ClientConfig, ClientService, MemorySecretStore};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn preferences() -> PushPreferences {
        PushPreferences {
            alerts_enabled: true,
            approvals_enabled: true,
            completion_enabled: false,
            live_activities_enabled: true,
        }
    }

    fn token(byte: &str) -> String {
        // Synthetic lowercase-hex fixture; never a real APNs token.
        byte.repeat(16)
    }

    fn push_input(device_token: &str) -> PushRegistrationInput {
        PushRegistrationInput {
            platform: PushPlatform::Ios,
            bundle_id: "com.whalerein.ios".to_owned(),
            environment: PushEnvironment::Sandbox,
            device_token: Some(device_token.to_owned()),
            push_to_start_token: Some(token("ab")),
            preferences: preferences(),
        }
    }

    fn instance(root: &std::path::Path) -> Arc<Instance> {
        let path = root.join("cloud.toml");
        Instance::write(
            &path,
            &ClientConfig::new(ClientService::WhaleReinCloud, "app"),
        )
        .unwrap();
        Arc::new(Instance::open(&path).unwrap())
    }

    fn signed_in_account(client: &AccountClient) -> SignedInAccount {
        SignedInAccount {
            account: AccountIdentity {
                id: "account-1".to_owned(),
                email: String::new(),
                issuer: client
                    .instance
                    .cloud
                    .as_ref()
                    .unwrap()
                    .definition
                    .issuer
                    .clone()
                    .unwrap(),
                subject: "subject-1".to_owned(),
            },
            workspace: AccountWorkspace {
                id: "workspace-1".to_owned(),
            },
        }
    }

    fn active_session(client: &AccountClient, account: SignedInAccount) -> Session {
        client.instance.bind_account(&account.scope()).unwrap();
        Session {
            id: "session-1".to_owned(),
            credential: "credential-1".to_owned(),
            revocation: "revocation-1".to_owned(),
            expires: u64::MAX,
            verified: account,
            regional: None,
            proof_key: "proof".to_owned(),
        }
    }

    async fn client_with_state(
        root: &std::path::Path,
        server: &MockServer,
    ) -> (AccountClient, Arc<dyn SecretStore>) {
        let instance = instance(root);
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let mut client = AccountClient::for_instance(instance, secrets.clone(), true, None)
            .await
            .unwrap();
        client.api = server.url();
        client.issuer = server.url().join("oidc").unwrap();
        let account = signed_in_account(&client);
        client
            .save(&AccountState {
                active: Some(active_session(&client, account)),
                ..AccountState::default()
            })
            .unwrap();
        (client, secrets)
    }

    /// Barrier-capable secret store for deterministic interleavings between a
    /// journal reader/writer and a concurrent operation.
    struct GatedSecretStore {
        inner: Arc<dyn SecretStore>,
        gate: std::sync::Mutex<GateState>,
        wake: std::sync::Condvar,
    }

    #[derive(Default)]
    struct GateState {
        block_load: bool,
        load_entered: bool,
        load_released: bool,
        block_save: bool,
        save_released: bool,
        save_attempts: usize,
    }

    impl GatedSecretStore {
        fn new(inner: Arc<dyn SecretStore>) -> Arc<Self> {
            Arc::new(Self {
                inner,
                gate: std::sync::Mutex::new(GateState::default()),
                wake: std::sync::Condvar::new(),
            })
        }

        fn arm_load(&self) {
            let mut gate = self.gate.lock().unwrap();
            gate.block_load = true;
            gate.load_entered = false;
            gate.load_released = false;
        }

        fn arm_save(&self) {
            let mut gate = self.gate.lock().unwrap();
            gate.block_save = true;
            gate.save_released = false;
            gate.save_attempts = 0;
        }

        async fn await_load(&self) {
            loop {
                if self.gate.lock().unwrap().load_entered {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }

        /// Blocking wait until at least `attempts` `save` calls have entered
        /// the store. Returns `false` when the timeout elapses first. Polls on
        /// the caller's thread so the barrier never depends on a runtime timer
        /// while a test task is parked inside a gated save.
        fn wait_for_save_attempts(&self, attempts: usize, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            loop {
                let seen = self.gate.lock().unwrap().save_attempts;
                if seen >= attempts {
                    return true;
                }
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn release_load(&self) {
            let mut gate = self.gate.lock().unwrap();
            gate.load_released = true;
            self.wake.notify_all();
        }

        fn release_save(&self) {
            let mut gate = self.gate.lock().unwrap();
            gate.save_released = true;
            self.wake.notify_all();
        }

        fn persisted_push(&self) -> PushState {
            let bytes = self
                .inner
                .load(ACCOUNT_SESSION)
                .unwrap()
                .expect("account state");
            let state: AccountState = serde_json::from_slice(&bytes).unwrap();
            state.push
        }
    }

    impl SecretStore for GatedSecretStore {
        fn load(&self, key: &str) -> Result<Option<Vec<u8>>, crate::api::SecretError> {
            // Read first, then pause: the paused caller has already observed
            // the pre-pause journal and will act on that stale snapshot once
            // released.
            let value = self.inner.load(key)?;
            let mut gate = self.gate.lock().unwrap();
            if gate.block_load {
                gate.block_load = false;
                gate.load_entered = true;
                self.wake.notify_all();
                while !gate.load_released {
                    gate = self.wake.wait(gate).unwrap();
                }
            }
            drop(gate);
            Ok(value)
        }

        fn save(&self, key: &str, value: &[u8]) -> Result<(), crate::api::SecretError> {
            let mut gate = self.gate.lock().unwrap();
            gate.save_attempts += 1;
            if gate.block_save {
                gate.block_save = false;
                self.wake.notify_all();
                while !gate.save_released {
                    gate = self.wake.wait(gate).unwrap();
                }
            }
            drop(gate);
            self.inner.save(key, value)
        }

        fn delete(&self, key: &str) -> Result<(), crate::api::SecretError> {
            self.inner.delete(key)
        }
    }

    async fn client_with_gated_state(
        root: &std::path::Path,
        server: &MockServer,
    ) -> (AccountClient, Arc<GatedSecretStore>) {
        let instance = instance(root);
        let store = GatedSecretStore::new(Arc::new(MemorySecretStore::new()));
        let secrets: Arc<dyn SecretStore> = store.clone();
        let mut client = AccountClient::for_instance(instance, secrets.clone(), true, None)
            .await
            .unwrap();
        client.api = server.url();
        client.issuer = server.url().join("oidc").unwrap();
        let account = signed_in_account(&client);
        client
            .save(&AccountState {
                active: Some(active_session(&client, account)),
                ..AccountState::default()
            })
            .unwrap();
        (client, store)
    }

    /// The real account scope string of one test client.
    #[allow(dead_code)]
    fn scope(client: &AccountClient) -> String {
        let state = load_state(&client.secrets).unwrap();
        scope_key(state.active.as_ref().unwrap())
    }

    #[tokio::test]
    async fn set_push_registration_persists_and_projects_presence_only() {
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_for_server = Arc::clone(&counter);
        let server = MockServer::start(Arc::new(move |_request| {
            counter_for_server.fetch_add(1, Ordering::SeqCst);
            MockResponse::empty(204)
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;

        let status = client
            .set_push_registration("device-1", Some(push_input(&token("cd"))))
            .await
            .unwrap();
        let registration = status.registration.clone().expect("persisted registration");
        assert_eq!(registration.platform, "ios");
        assert_eq!(registration.bundle_id, "com.whalerein.ios");
        assert_eq!(registration.environment, "sandbox");
        assert!(registration.has_device_token);
        assert!(registration.has_push_to_start_token);
        assert_eq!(registration.device_token_fingerprint.len(), 8);
        assert!(!status.sync_pending, "204 settles the journal");
        assert!(status.last_error_code.is_none());
        assert!(status.registration_ready);
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        // The projection never carries the token.
        let rendered = serde_json::to_string(&status).unwrap();
        assert!(!rendered.contains(&token("cd")));
        assert!(!rendered.contains(&token("ab")));

        // A second identical set is a strict no-op: no write, no request. This is
        // what keeps a foreground re-entry from re-sending the same PUT for
        // every projection of the retained token.
        let revision = load_state(&secrets).unwrap().push.revision;
        let status = client
            .set_push_registration("device-1", Some(push_input(&token("cd"))))
            .await
            .unwrap();
        assert!(status.registration_ready);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        assert_eq!(
            load_state(&secrets).unwrap().push.revision,
            revision,
            "an identical settled intent must not touch the journal"
        );
    }

    /// A failed leg keeps its error, so an identical set must not be treated as
    /// a no-op: it is the caller asking for a retry.
    #[tokio::test]
    async fn a_failed_registration_is_retried_by_an_identical_set() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_for_server = Arc::clone(&attempts);
        let fail_first = Arc::new(AtomicUsize::new(1));
        let server = MockServer::start(Arc::new(move |_request| {
            attempts_for_server.fetch_add(1, Ordering::SeqCst);
            if fail_first.swap(0, Ordering::SeqCst) == 1 {
                MockResponse::empty(503)
            } else {
                MockResponse::empty(204)
            }
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;

        let failed = client
            .set_push_registration("device-1", Some(push_input(&token("31"))))
            .await
            .unwrap();
        assert!(failed.sync_pending);
        assert_eq!(failed.last_error_code.as_deref(), Some("unavailable"));

        let retried = client
            .set_push_registration("device-1", Some(push_input(&token("31"))))
            .await
            .unwrap();
        assert!(retried.registration_ready);
        assert!(retried.last_error_code.is_none());
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "the identical set retried the failed leg instead of short-circuiting"
        );
    }

    /// Two identical sets that race must still produce exactly one round trip.
    /// The comparison and the write share the profile lock, so the loser
    /// observes the winner's journal instead of bumping the revision again, and
    /// the in-flight coalescing makes its flush a network-free no-op.
    #[tokio::test]
    async fn concurrent_identical_sets_issue_one_round_trip() {
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_for_server = Arc::clone(&counter);
        let server = MockServer::start(Arc::new(move |_request| {
            counter_for_server.fetch_add(1, Ordering::SeqCst);
            MockResponse::empty(204)
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;
        let client = Arc::new(client);

        let (left, right) = tokio::join!(
            client.set_push_registration("device-1", Some(push_input(&token("ab")))),
            client.set_push_registration("device-1", Some(push_input(&token("ab")))),
        );
        assert!(left.is_ok(), "{left:?}");
        assert!(right.is_ok(), "{right:?}");
        assert!(
            left.unwrap().registration_ready,
            "every identical concurrent caller observes the settled registration"
        );
        assert!(
            right.unwrap().registration_ready,
            "the coalesced caller must not be stranded on an interim pending status"
        );
        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "identical concurrent sets must share one round trip"
        );
        assert!(client.push_status().unwrap().registration_ready);
    }

    /// The focused Live Activity leg is idempotent the same way: re-asserting
    /// the settled binding writes nothing and sends nothing.
    #[tokio::test]
    async fn a_settled_identical_live_activity_is_a_zero_write_no_op() {
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_for_server = Arc::clone(&counter);
        let server = MockServer::start(Arc::new(move |_request| {
            counter_for_server.fetch_add(1, Ordering::SeqCst);
            MockResponse::empty(204)
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;
        let binding = LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: "a".repeat(32),
            activity_token: Some(token("57")),
            started_at_unix_ms: 1_000,
        };
        client
            .set_live_activity_registration("device-1", "", Some(binding.clone()))
            .await
            .unwrap();
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        let revision = load_state(&secrets).unwrap().push.revision;

        let status = client
            .set_live_activity_registration("device-1", "", Some(binding))
            .await
            .unwrap();
        assert!(!status.sync_pending);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        assert_eq!(
            load_state(&secrets).unwrap().push.revision,
            revision,
            "an identical settled binding must not touch the journal"
        );
    }

    /// A foreground re-entry fires the same projection from several callbacks.
    /// Every duplicate that lands while the first request is in flight must be
    /// coalesced into it instead of opening its own round trip.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn identical_registrations_coalesce_into_the_in_flight_flush() {
        let requests = Arc::new(AtomicUsize::new(0));
        let first_in_flight = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let server = {
            let requests = Arc::clone(&requests);
            let first_in_flight = Arc::clone(&first_in_flight);
            let release = Arc::clone(&release);
            MockServer::start_async(Arc::new(move |request| {
                let requests = Arc::clone(&requests);
                let first_in_flight = Arc::clone(&first_in_flight);
                let release = Arc::clone(&release);
                Box::pin(async move {
                    if request.method == "PUT" && request.path.ends_with("/push-token") {
                        // Only the first request is held; any unexpected
                        // duplicate still answers so the assertions below fail
                        // with a count instead of hanging the test.
                        if requests.fetch_add(1, Ordering::SeqCst) == 0 {
                            first_in_flight.notify_one();
                            release.notified().await;
                        }
                    }
                    MockResponse::empty(204)
                })
            }))
            .await
        };
        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;
        let client = Arc::new(client);

        let first = {
            let client = Arc::clone(&client);
            tokio::spawn(async move {
                client
                    .set_push_registration("device-1", Some(push_input(&token("c3"))))
                    .await
            })
        };
        first_in_flight.notified().await;
        let revision = load_state(&secrets).unwrap().push.revision;

        let duplicates: Vec<_> = (0..4)
            .map(|_| {
                let client = Arc::clone(&client);
                tokio::spawn(async move {
                    client
                        .set_push_registration("device-1", Some(push_input(&token("c3"))))
                        .await
                })
            })
            .collect();
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "identical concurrent sets must coalesce into one in-flight request"
        );
        assert_eq!(
            load_state(&secrets).unwrap().push.revision,
            revision,
            "a duplicate must not re-arm the identical intent's revision"
        );

        release.notify_one();
        let status = first.await.unwrap().unwrap();
        assert!(status.registration_ready);
        // Duplicate callers await the owner's settlement instead of returning
        // an interim pending snapshot that a newer controller generation could
        // strand. They all observe the same completed registration.
        for duplicate in duplicates {
            let status = duplicate.await.unwrap().unwrap();
            assert!(
                status.registration.is_some(),
                "the duplicate still projects the retained registration"
            );
            assert!(
                status.registration_ready,
                "a coalesced duplicate must observe the settled registration"
            );
        }
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retryable_failures_keep_the_outbox_pending() {
        let server = MockServer::start(Arc::new(|_request| MockResponse::empty(503))).await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;

        let status = client
            .set_push_registration("device-1", Some(push_input(&token("ef"))))
            .await
            .unwrap();
        assert!(status.registration.is_some());
        assert!(status.sync_pending);
        assert_eq!(status.last_error_code.as_deref(), Some("unavailable"));
        assert!(!status.registration_ready);
    }

    #[tokio::test]
    async fn definitive_rejections_drop_the_desired_registration() {
        let server = MockServer::start(Arc::new(|_request| MockResponse::empty(404))).await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;

        let status = client
            .set_push_registration("device-1", Some(push_input(&token("12"))))
            .await
            .unwrap();
        assert!(status.registration.is_none());
        assert!(!status.sync_pending);
        assert_eq!(status.last_error_code.as_deref(), Some("rejected"));
    }

    #[tokio::test]
    async fn protocol_failures_keep_the_registration_visible_but_not_ready() {
        let server = MockServer::start(Arc::new(|_request| MockResponse::empty(426))).await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;

        let status = client
            .set_push_registration("device-1", Some(push_input(&token("ab"))))
            .await
            .unwrap();
        assert!(status.registration.is_some());
        assert!(!status.sync_pending, "a protocol rejection settles the leg");
        assert_eq!(status.last_error_code.as_deref(), Some("protocol"));
        assert!(!status.registration_ready);
    }

    #[tokio::test]
    async fn clear_push_registration_sends_delete_and_drops_local_state() {
        let deleted = Arc::new(AtomicUsize::new(0));
        let deleted_for_server = Arc::clone(&deleted);
        let server = MockServer::start(Arc::new(move |request| {
            if request.method == "DELETE" {
                deleted_for_server.fetch_add(1, Ordering::SeqCst);
            }
            MockResponse::empty(204)
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;
        client
            .set_push_registration("device-1", Some(push_input(&token("34"))))
            .await
            .unwrap();

        let status = client
            .set_push_registration("device-1", None)
            .await
            .unwrap();
        assert!(status.registration.is_none());
        assert!(!status.sync_pending);
        assert_eq!(deleted.load(Ordering::SeqCst), 1);
        assert!(!status.registration_ready);
    }

    #[tokio::test]
    async fn live_activity_binding_binds_and_unbinds() {
        let server = MockServer::start(Arc::new(|_request| MockResponse::empty(204))).await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;

        let binding = LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: "a".repeat(32),
            activity_token: Some(token("56")),
            started_at_unix_ms: 1_000,
        };
        let status = client
            .set_live_activity_registration("device-1", "", Some(binding))
            .await
            .unwrap();
        let live = status.live_activity.expect("binding projection");
        assert_eq!(live.host_id, "host-1");
        assert_eq!(live.route_key, "a".repeat(32));
        assert!(live.has_activity_token);
        assert_eq!(live.started_at_unix_ms, 1_000);

        let status = client
            .set_live_activity_registration("device-1", "", None)
            .await
            .unwrap();
        assert!(status.live_activity.is_none());
        assert!(!status.sync_pending);
    }

    #[tokio::test]
    async fn host_removal_clears_only_the_matching_binding() {
        let server = MockServer::start(Arc::new(|_request| MockResponse::empty(204))).await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;
        let binding = LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: "b".repeat(32),
            activity_token: Some(token("78")),
            started_at_unix_ms: 1,
        };
        client
            .set_live_activity_registration("device-1", "", Some(binding))
            .await
            .unwrap();

        // A different Host leaves the focus alone.
        let status = client
            .clear_live_activity_for_host("device-1", "host-2")
            .await
            .unwrap();
        assert!(status.live_activity.is_some());

        let status = client
            .clear_live_activity_for_host("device-1", "host-1")
            .await
            .unwrap();
        assert!(status.live_activity.is_none());
        assert!(!status.sync_pending);
    }

    #[tokio::test]
    async fn no_cloud_session_is_a_safe_no_op() {
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_for_server = Arc::clone(&counter);
        let server = MockServer::start(Arc::new(move |_request| {
            counter_for_server.fetch_add(1, Ordering::SeqCst);
            MockResponse::empty(204)
        }))
        .await;
        let instance = instance(tempfile::tempdir().unwrap().path());
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let mut client = AccountClient::for_instance(instance, secrets, true, None)
            .await
            .unwrap();
        client.api = server.url();
        client.issuer = server.url().join("oidc").unwrap();

        let status = client
            .set_push_registration("device-1", Some(push_input(&token("9a"))))
            .await
            .unwrap();
        assert!(status.registration.is_none());
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn invalid_inputs_are_rejected_before_any_request() {
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_for_server = Arc::clone(&counter);
        let server = MockServer::start(Arc::new(move |_request| {
            counter_for_server.fetch_add(1, Ordering::SeqCst);
            MockResponse::empty(204)
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;

        for input in [
            push_input("NOT-HEX"),
            push_input("abc"),
            push_input(&"a".repeat(30)),
            PushRegistrationInput {
                push_to_start_token: Some("b".repeat(30)),
                ..push_input(&token("bc"))
            },
            PushRegistrationInput {
                device_token: None,
                ..push_input(&token("bc"))
            },
            PushRegistrationInput {
                bundle_id: "bad bundle".to_owned(),
                ..push_input(&token("de"))
            },
        ] {
            let error = client
                .set_push_registration("device-1", Some(input))
                .await
                .unwrap_err();
            assert!(matches!(error, CoreError::InvalidInput(_)), "{error}");
        }
        let binding = LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: "short".to_owned(),
            activity_token: Some(token("f0")),
            started_at_unix_ms: 1,
        };
        let error = client
            .set_live_activity_registration("device-1", "", Some(binding))
            .await
            .unwrap_err();
        assert!(matches!(error, CoreError::InvalidInput(_)));
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn set_push_registration_replaces_a_foreign_scope_journal_and_flushes_it() {
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_for_server = Arc::clone(&counter);
        let server = MockServer::start(Arc::new(move |_request| {
            counter_for_server.fetch_add(1, Ordering::SeqCst);
            MockResponse::empty(204)
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;
        // Seed a journal stamped for a different account.
        let mut state = load_state(&secrets).unwrap();
        state.push.account_scope = Some("other-issuer\nother-subject\nother-workspace".to_owned());
        state.push.registration_pending = true;
        state.push.bump();
        client.save(&state).unwrap();

        let status = client
            .set_push_registration("device-1", Some(push_input(&token("11"))))
            .await
            .unwrap();
        // The new set re-stamps the journal for the current account and flushes.
        assert!(status.registration_ready);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cleanup_drops_the_journal_even_when_the_delete_fails() {
        let server = MockServer::start(Arc::new(|_request| MockResponse::empty(503))).await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;
        client
            .set_push_registration("device-1", Some(push_input(&token("22"))))
            .await
            .unwrap();

        client
            .cleanup_push_registration(Some("device-1"))
            .await
            .unwrap();
        let status = client.push_status().unwrap();
        assert!(status.registration.is_none());
        assert!(!status.sync_pending);
    }

    #[tokio::test]
    async fn retry_flushes_a_pending_journal_only_once_settled() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_for_server = Arc::clone(&attempts);
        let fail_first = Arc::new(AtomicUsize::new(1));
        let server = MockServer::start(Arc::new(move |_request| {
            attempts_for_server.fetch_add(1, Ordering::SeqCst);
            if fail_first.swap(0, Ordering::SeqCst) == 1 {
                MockResponse::empty(503)
            } else {
                MockResponse::empty(204)
            }
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;
        let status = client
            .set_push_registration("device-1", Some(push_input(&token("33"))))
            .await
            .unwrap();
        assert!(status.sync_pending);

        let status = client.retry_push_registration("device-1").await.unwrap();
        assert!(status.registration_ready);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        // Nothing pending: no further request.
        client.retry_push_registration("device-1").await.unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_stale_result_never_overwrites_a_newer_intent() {
        let server = MockServer::start(Arc::new(|_request| MockResponse::empty(204))).await;
        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;
        let status = client
            .set_push_registration("device-1", Some(push_input(&token("44"))))
            .await
            .unwrap();
        let revision = load_state(&secrets).unwrap().push.revision;
        // Simulate a newer intent landing while the old request was in flight.
        let mut state = load_state(&secrets).unwrap();
        state.push.registration_pending = true;
        state.push.bump();
        client.save(&state).unwrap();
        let newer_revision = load_state(&secrets).unwrap().push.revision;
        assert_ne!(revision, newer_revision);

        let outcome = client
            .settle_registration(None, revision, &scope(&client), Ok(()))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            Settlement::Reconcile,
            "a stale settlement must ask the caller to re-assert the newer intent"
        );
        let state = load_state(&secrets).unwrap().push;
        assert!(
            state.registration_pending,
            "a stale settlement must not clear a newer intent"
        );
        assert!(status.registration.is_some());
    }

    #[tokio::test]
    async fn sync_error_codes_are_content_free() {
        assert_eq!(
            sync_error_code(&AccountError::Unauthorized),
            "authentication_required"
        );
        assert_eq!(
            sync_error_code(&AccountError::SessionExpired),
            "authentication_required"
        );
        assert_eq!(sync_error_code(&AccountError::Timeout), "timeout");
        assert_eq!(sync_error_code(&AccountError::Protocol), "protocol");
        assert_eq!(sync_error_code(&AccountError::NotFound), "rejected");
        assert_eq!(
            sync_error_code(&AccountError::InvalidInput("x".to_owned())),
            "rejected"
        );
        assert_eq!(sync_error_code(&AccountError::Unavailable), "unavailable");
    }

    #[test]
    fn token_fingerprints_are_truncated_and_token_free() {
        let fingerprint = token_fingerprint("deadbeef");
        assert_eq!(fingerprint.len(), 8);
        assert!(!fingerprint.contains("deadbeef"));
        assert_eq!(fingerprint, token_fingerprint("deadbeef"));
        assert_ne!(fingerprint, token_fingerprint("deadbeee"));
    }

    #[tokio::test]
    async fn clear_push_registration_also_clears_stale_live_activity() {
        let requests = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let requests_for_server = Arc::clone(&requests);
        let server = MockServer::start(Arc::new(move |request| {
            requests_for_server
                .lock()
                .unwrap()
                .push((request.method.clone(), request.path.clone()));
            MockResponse::empty(204)
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;

        client
            .set_push_registration("device-1", Some(push_input(&token("55"))))
            .await
            .unwrap();
        let binding = LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: "c".repeat(32),
            activity_token: Some(token("66")),
            started_at_unix_ms: 1_000,
        };
        let bound = client
            .set_live_activity_registration("device-1", "", Some(binding))
            .await
            .unwrap();
        assert!(bound.live_activity.is_some());

        requests.lock().unwrap().clear();
        let cleared = client
            .set_push_registration("device-1", None)
            .await
            .unwrap();
        assert!(cleared.registration.is_none());
        assert!(cleared.live_activity.is_none());
        assert!(!cleared.sync_pending);
        let persisted = load_state(&secrets).unwrap().push;
        assert!(persisted.live_activity.is_none());
        assert!(!persisted.live_activity_pending);
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            &[(
                "DELETE".to_owned(),
                "/api/v1/devices/device-1/push-token".to_owned()
            )]
        );
    }

    #[tokio::test]
    async fn flush_drops_live_activity_only_journal_from_another_scope() {
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_for_server = Arc::clone(&counter);
        let server = MockServer::start(Arc::new(move |_request| {
            counter_for_server.fetch_add(1, Ordering::SeqCst);
            MockResponse::empty(204)
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;

        let mut state = load_state(&secrets).unwrap();
        state.push.account_scope = Some("other-issuer\nother-subject\nother-workspace".to_owned());
        state.push.registration_pending = false;
        state.push.live_activity_pending = true;
        state.push.live_activity = Some(DesiredLiveActivity {
            host_id: "host-1".to_owned(),
            route_key: "d".repeat(32),
            activity_token: token("77"),
            started_at_unix_ms: 1_000,
        });
        state.push.bump();
        client.save(&state).unwrap();

        let status = client.retry_push_registration("device-1").await.unwrap();
        assert!(status.live_activity.is_none());
        assert!(!status.sync_pending);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        assert!(load_state(&secrets).unwrap().push.is_empty());
    }

    /// A failed Live Activity bind must not revoke the alert-registration
    /// readiness the shell uses to suppress the local fallback notification.
    #[tokio::test]
    async fn live_activity_failure_keeps_alert_registration_ready() {
        let server = MockServer::start(Arc::new(|request| {
            if request.path.ends_with("/live-activity") {
                MockResponse::empty(503)
            } else {
                MockResponse::empty(204)
            }
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;

        let status = client
            .set_push_registration("device-1", Some(push_input(&token("cc"))))
            .await
            .unwrap();
        assert!(status.registration_ready);

        let binding = LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: "e".repeat(32),
            activity_token: Some(token("dd")),
            started_at_unix_ms: 1_000,
        };
        let status = client
            .set_live_activity_registration("device-1", "", Some(binding))
            .await
            .unwrap();
        assert!(status.registration.is_some());
        assert!(status.sync_pending, "the Live Activity leg is pending");
        assert_eq!(status.last_error_code.as_deref(), Some("unavailable"));
        assert!(
            status.registration_ready,
            "alert delivery is still registered while only the Live Activity leg failed"
        );
    }

    /// A successful Live Activity leg must not erase a still-failing alert
    /// registration leg: the reported error must describe the leg that failed.
    #[tokio::test]
    async fn live_activity_success_does_not_erase_registration_error() {
        let server = MockServer::start(Arc::new(|request| {
            if request.path.ends_with("/push-token") {
                MockResponse::empty(503)
            } else {
                MockResponse::empty(204)
            }
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;

        let status = client
            .set_push_registration("device-1", Some(push_input(&token("ee"))))
            .await
            .unwrap();
        assert!(status.sync_pending);
        assert_eq!(status.last_error_code.as_deref(), Some("unavailable"));

        let binding = LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: "f".repeat(32),
            activity_token: Some(token("12")),
            started_at_unix_ms: 1_000,
        };
        let status = client
            .set_live_activity_registration("device-1", "", Some(binding))
            .await
            .unwrap();
        assert!(status.registration.is_some());
        assert!(status.sync_pending, "the registration leg is still pending");
        assert_eq!(
            status.last_error_code.as_deref(),
            Some("unavailable"),
            "the failing registration leg's error must survive the Live Activity success"
        );
        assert!(!status.registration_ready);
    }

    #[test]
    fn sign_in_revalidation_drops_a_foreign_scope_journal_and_marks_confirmed_legs_pending() {
        let registration = DesiredRegistration {
            platform: "ios".to_owned(),
            bundle_id: "com.whalerein.ios".to_owned(),
            environment: "sandbox".to_owned(),
            device_token: token("ab"),
            push_to_start_token: None,
            preferences: StoredPreferences::default(),
        };
        let binding = DesiredLiveActivity {
            host_id: "host-1".to_owned(),
            route_key: "a".repeat(32),
            activity_token: token("cd"),
            started_at_unix_ms: 5,
        };

        // A confirmed journal from another account is dropped, and the
        // re-stamped revision stays ahead of the dropped one so an in-flight
        // settlement from the old journal cannot apply to the new scope.
        let mut foreign = PushState {
            revision: 7,
            registration: Some(registration.clone()),
            registration_pending: false,
            live_activity: Some(binding.clone()),
            live_activity_pending: false,
            account_scope: Some("issuer\nother\nworkspace".to_owned()),
            ..PushState::default()
        };
        foreign.reconcile_after_sign_in("issuer\nsubject\nworkspace");
        assert!(foreign.registration.is_none());
        assert!(foreign.live_activity.is_none());
        assert!(!foreign.registration_pending);
        assert!(!foreign.live_activity_pending);
        assert_eq!(
            foreign.account_scope.as_deref(),
            Some("issuer\nsubject\nworkspace")
        );
        assert_eq!(foreign.revision, 8);

        // A same-scope journal keeps its desired state but both confirmed legs
        // become pending, and an already pending leg still advances the
        // revision.
        let mut retained = PushState {
            revision: 3,
            registration: Some(registration),
            registration_pending: false,
            live_activity: Some(binding),
            live_activity_pending: false,
            account_scope: Some("issuer\nsubject\nworkspace".to_owned()),
            ..PushState::default()
        };
        retained.reconcile_after_sign_in("issuer\nsubject\nworkspace");
        assert!(retained.registration.is_some());
        assert!(retained.live_activity.is_some());
        assert!(retained.registration_pending);
        assert!(retained.live_activity_pending);
        assert_eq!(retained.revision, 4);
        let projection = projection(&retained);
        assert!(projection.sync_pending);
        assert!(!projection.registration_ready);
        retained.reconcile_after_sign_in("issuer\nsubject\nworkspace");
        assert_eq!(retained.revision, 5);
    }

    #[tokio::test]
    async fn expired_session_reports_push_not_ready_and_opt_out_clears_retained_journal() {
        let server = MockServer::start(Arc::new(|_| MockResponse::empty(204))).await;
        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;

        let status = client
            .set_push_registration("device-1", Some(push_input(&token("ab"))))
            .await
            .unwrap();
        assert!(status.registration_ready);

        // Expire the active Cloud session while retaining the push journal (simulating
        // wall-clock expiry or a 401 session invalidation).
        let mut stored = load_state(&secrets).unwrap();
        stored.active.as_mut().unwrap().expires = 1;
        let bytes = Zeroizing::new(serde_json::to_vec(&stored).unwrap());
        secrets.save(ACCOUNT_SESSION, &bytes).unwrap();

        let expired_status = client.push_status().unwrap();
        assert!(
            !expired_status.registration_ready,
            "an expired Cloud session cannot receive remote APNs alerts and must not suppress local fallback notifications"
        );

        // Explicit opt-out / OS permission denial while expired must erase the
        // retained token locally so a future sign-in cannot re-upload it, while
        // keeping the pending DELETE scoped to the prior account.
        let cleared = client
            .set_push_registration("device-1", None)
            .await
            .unwrap();
        assert!(cleared.registration.is_none());
        assert!(cleared.sync_pending);
        let persisted = load_state(&secrets).unwrap().push;
        assert!(
            persisted.registration.is_none(),
            "clearing push registration while expired/signed-out must erase retained device token"
        );
        assert!(persisted.registration_pending);
        assert!(persisted.account_scope.is_some());
    }

    #[test]
    fn desired_live_activity_validates_host_id_using_proto_rules() {
        let valid_input = |host_id: String| LiveActivityRegistrationInput {
            host_id,
            route_key: "a".repeat(32),
            activity_token: Some(token("ab")),
            started_at_unix_ms: 1_000,
        };

        for len in [129usize, 200] {
            let host_id = "h".repeat(len);
            assert!(
                DesiredLiveActivity::from_input(valid_input(host_id)).is_ok(),
                "valid {len}-byte host id should be accepted"
            );
        }

        let too_long = "h".repeat(201);
        assert!(
            DesiredLiveActivity::from_input(valid_input(too_long)).is_err(),
            "201-byte host id should be rejected"
        );

        for invalid in ["", ".", "..", "../host", "host:1", "host/1", "host|1"] {
            assert!(
                DesiredLiveActivity::from_input(valid_input(invalid.to_owned())).is_err(),
                "invalid host id {invalid:?} should be rejected"
            );
        }
    }

    #[tokio::test]
    async fn expired_opt_out_flushes_delete_on_same_account_and_drops_on_different_account() {
        let requests = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let requests_for_server = Arc::clone(&requests);
        let server = MockServer::start(Arc::new(move |request| {
            requests_for_server
                .lock()
                .unwrap()
                .push((request.method.clone(), request.path.clone()));
            MockResponse::empty(204)
        }))
        .await;

        // 1) Push registration opt-out while expired -> same-account re-sign-in flushes DELETE.
        let root_same = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root_same.path(), &server).await;
        client
            .set_push_registration("device-1", Some(push_input(&token("ab"))))
            .await
            .unwrap();
        let mut stored = load_state(&secrets).unwrap();
        let same_scope = scope_key(stored.active.as_ref().unwrap());
        stored.active.as_mut().unwrap().expires = 1;
        client.save(&stored).unwrap();

        requests.lock().unwrap().clear();
        let status = client
            .set_push_registration("device-1", None)
            .await
            .unwrap();
        assert!(status.registration.is_none());
        assert!(status.sync_pending);
        assert!(requests.lock().unwrap().is_empty());

        let mut stored = load_state(&secrets).unwrap();
        stored.active.as_mut().unwrap().expires = unix_now() + 3_600;
        stored.push.reconcile_after_sign_in(&same_scope);
        client.save(&stored).unwrap();

        let flushed = client.retry_push_registration("device-1").await.unwrap();
        assert!(flushed.registration.is_none());
        assert!(!flushed.sync_pending);
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            &[(
                "DELETE".to_owned(),
                "/api/v1/devices/device-1/push-token".to_owned()
            )]
        );

        // 2) Push registration opt-out while expired -> different-account re-sign-in drops journal without DELETE.
        let root_other = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root_other.path(), &server).await;
        client
            .set_push_registration("device-1", Some(push_input(&token("cd"))))
            .await
            .unwrap();
        let mut stored = load_state(&secrets).unwrap();
        let active_scope = scope_key(stored.active.as_ref().unwrap());
        stored.active.as_mut().unwrap().expires = 1;
        stored.push.account_scope = Some("other-issuer\nother-subject\nother-workspace".to_owned());
        client.save(&stored).unwrap();

        client
            .set_push_registration("device-1", None)
            .await
            .unwrap();
        let persisted = load_state(&secrets).unwrap().push;
        assert!(persisted.registration.is_none());
        assert!(persisted.registration_pending);
        assert_eq!(
            persisted.account_scope.as_deref(),
            Some("other-issuer\nother-subject\nother-workspace")
        );

        requests.lock().unwrap().clear();
        let mut stored = load_state(&secrets).unwrap();
        stored.active.as_mut().unwrap().expires = unix_now() + 3_600;
        stored.push.reconcile_after_sign_in(&active_scope);
        client.save(&stored).unwrap();

        let flushed = client.retry_push_registration("device-1").await.unwrap();
        assert!(flushed.registration.is_none());
        assert!(!flushed.sync_pending);
        assert!(
            requests.lock().unwrap().is_empty(),
            "re-sign-in to a different account must not send DELETE to the wrong account"
        );
    }

    #[tokio::test]
    async fn expired_live_activity_opt_out_flushes_delete_on_same_account_and_drops_on_different_account(
    ) {
        let requests = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let requests_for_server = Arc::clone(&requests);
        let server = MockServer::start(Arc::new(move |request| {
            requests_for_server
                .lock()
                .unwrap()
                .push((request.method.clone(), request.path.clone()));
            MockResponse::empty(204)
        }))
        .await;

        let binding = LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: "b".repeat(32),
            activity_token: Some(token("ef")),
            started_at_unix_ms: 1_000,
        };

        // 1) Live Activity opt-out while expired -> same-account re-sign-in flushes DELETE.
        let root_same = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root_same.path(), &server).await;
        client
            .set_live_activity_registration("device-1", "", Some(binding.clone()))
            .await
            .unwrap();
        let mut stored = load_state(&secrets).unwrap();
        let same_scope = scope_key(stored.active.as_ref().unwrap());
        stored.active.as_mut().unwrap().expires = 1;
        client.save(&stored).unwrap();

        requests.lock().unwrap().clear();
        let status = client
            .set_live_activity_registration("device-1", "", None)
            .await
            .unwrap();
        assert!(status.live_activity.is_none());
        assert!(status.sync_pending);
        assert!(requests.lock().unwrap().is_empty());

        let mut stored = load_state(&secrets).unwrap();
        stored.active.as_mut().unwrap().expires = unix_now() + 3_600;
        stored.push.reconcile_after_sign_in(&same_scope);
        client.save(&stored).unwrap();

        let flushed = client.retry_push_registration("device-1").await.unwrap();
        assert!(flushed.live_activity.is_none());
        assert!(!flushed.sync_pending);
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            &[(
                "DELETE".to_owned(),
                "/api/v1/devices/device-1/live-activity".to_owned()
            )]
        );

        // 2) Live Activity opt-out while expired -> different-account re-sign-in drops journal without DELETE.
        let root_other = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root_other.path(), &server).await;
        client
            .set_live_activity_registration("device-1", "", Some(binding))
            .await
            .unwrap();
        let mut stored = load_state(&secrets).unwrap();
        let active_scope = scope_key(stored.active.as_ref().unwrap());
        stored.active.as_mut().unwrap().expires = 1;
        stored.push.account_scope = Some("other-issuer\nother-subject\nother-workspace".to_owned());
        client.save(&stored).unwrap();

        client
            .set_live_activity_registration("device-1", "", None)
            .await
            .unwrap();
        let persisted = load_state(&secrets).unwrap().push;
        assert!(persisted.live_activity.is_none());
        assert!(persisted.live_activity_pending);
        assert_eq!(
            persisted.account_scope.as_deref(),
            Some("other-issuer\nother-subject\nother-workspace")
        );

        requests.lock().unwrap().clear();
        let mut stored = load_state(&secrets).unwrap();
        stored.active.as_mut().unwrap().expires = unix_now() + 3_600;
        stored.push.reconcile_after_sign_in(&active_scope);
        client.save(&stored).unwrap();

        let flushed = client.retry_push_registration("device-1").await.unwrap();
        assert!(flushed.live_activity.is_none());
        assert!(!flushed.sync_pending);
        assert!(
            requests.lock().unwrap().is_empty(),
            "re-sign-in to a different account must not send live-activity DELETE to the wrong account"
        );
    }

    /// A slower, older registration round trip that lands on Cloud after a
    /// newer one must not leave Cloud holding the older desired token while the
    /// local journal reports the newer token as confirmed.
    ///
    /// The mock uses an async handler: blocking a runtime worker on the older
    /// request can strand the woken task on that worker's local queue.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_superseded_registration_round_trip_does_not_leave_the_newer_token_unconfirmed() {
        let token_a = token("aa");
        let token_b = token("bb");
        let last_token = Arc::new(std::sync::Mutex::new(None::<String>));
        let last_for_server = Arc::clone(&last_token);
        let a_in_flight = Arc::new(tokio::sync::Notify::new());
        let a_in_flight_for_server = Arc::clone(&a_in_flight);
        let release_a = Arc::new(tokio::sync::Notify::new());
        let release_a_for_server = Arc::clone(&release_a);
        let token_a_for_server = token_a.clone();
        let server = MockServer::start_async(Arc::new(move |request| {
            let last = Arc::clone(&last_for_server);
            let a_in_flight = Arc::clone(&a_in_flight_for_server);
            let release_a = Arc::clone(&release_a_for_server);
            let token_a = token_a_for_server.clone();
            Box::pin(async move {
                if request.method == "PUT" && request.path.ends_with("/push-token") {
                    let body: serde_json::Value =
                        serde_json::from_slice(&request.body).unwrap_or_default();
                    let token = body["deviceToken"].as_str().unwrap_or("").to_owned();
                    if token == token_a {
                        // Hold the older request's application until the newer
                        // registration has already been applied and answered.
                        a_in_flight.notify_one();
                        release_a.notified().await;
                    }
                    *last.lock().expect("last token") = Some(token);
                }
                MockResponse::empty(204)
            })
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;
        let client = Arc::new(client);

        let first = {
            let client = Arc::clone(&client);
            let token = token_a.clone();
            tokio::spawn(async move {
                client
                    .set_push_registration("device-1", Some(push_input(&token)))
                    .await
            })
        };
        a_in_flight.notified().await;

        let newer = client
            .set_push_registration("device-1", Some(push_input(&token_b)))
            .await
            .unwrap();
        assert!(newer.registration_ready, "the newer registration confirms");

        release_a.notify_one();
        let _ = first.await.expect("join first");

        assert_eq!(
            last_token.lock().expect("last token").as_deref(),
            Some(token_b.as_str()),
            "the Cloud registration must hold the newest desired token after an older round trip lands"
        );
        let status = client.push_status().unwrap();
        assert!(
            status.registration_ready,
            "local readiness must still match the newest confirmed registration"
        );
        assert_eq!(
            status
                .registration
                .map(|registration| registration.device_token_fingerprint),
            Some(token_fingerprint(&token_b))
        );
    }

    /// The focused Live Activity leg has the same round-trip ordering hazard:
    /// an older token rotation that lands after a newer one must not leave
    /// Cloud holding the older activity binding.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_superseded_live_activity_round_trip_does_not_leave_the_newer_binding() {
        let token_a = token("a1");
        let token_b = token("b2");
        let route_a = "a".repeat(32);
        let route_b = "b".repeat(32);
        let last_token = Arc::new(std::sync::Mutex::new(None::<String>));
        let last_for_server = Arc::clone(&last_token);
        let a_in_flight = Arc::new(tokio::sync::Notify::new());
        let a_in_flight_for_server = Arc::clone(&a_in_flight);
        let release_a = Arc::new(tokio::sync::Notify::new());
        let release_a_for_server = Arc::clone(&release_a);
        let token_a_for_server = token_a.clone();
        let server = MockServer::start_async(Arc::new(move |request| {
            let last = Arc::clone(&last_for_server);
            let a_in_flight = Arc::clone(&a_in_flight_for_server);
            let release_a = Arc::clone(&release_a_for_server);
            let token_a = token_a_for_server.clone();
            Box::pin(async move {
                if request.method == "PUT" && request.path.ends_with("/live-activity") {
                    let body: serde_json::Value =
                        serde_json::from_slice(&request.body).unwrap_or_default();
                    let token = body["activityToken"].as_str().unwrap_or("").to_owned();
                    if token == token_a {
                        a_in_flight.notify_one();
                        release_a.notified().await;
                    }
                    *last.lock().expect("last token") = Some(token);
                }
                MockResponse::empty(204)
            })
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;
        let client = Arc::new(client);
        let binding_a = LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: route_a.clone(),
            activity_token: Some(token_a.clone()),
            started_at_unix_ms: 1_000,
        };
        let binding_b = LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: route_b.clone(),
            activity_token: Some(token_b.clone()),
            started_at_unix_ms: 1_000,
        };

        let first = {
            let client = Arc::clone(&client);
            tokio::spawn(async move {
                client
                    .set_live_activity_registration("device-1", "", Some(binding_a))
                    .await
            })
        };
        a_in_flight.notified().await;

        let newer = client
            .set_live_activity_registration("device-1", "", Some(binding_b))
            .await
            .unwrap();
        assert_eq!(
            newer
                .live_activity
                .as_ref()
                .map(|binding| binding.route_key.as_str()),
            Some(route_b.as_str()),
            "the newer binding confirms locally"
        );

        release_a.notify_one();
        let _ = first.await.expect("join first");

        assert_eq!(
            last_token.lock().expect("last token").as_deref(),
            Some(token_b.as_str()),
            "Cloud must hold the newest focused activity after an older round trip lands"
        );
        let status = client.push_status().unwrap();
        assert!(!status.sync_pending);
        assert!(status.last_error_code.is_none());
        assert_eq!(
            status
                .live_activity
                .map(|binding| binding.route_key)
                .as_deref(),
            Some(route_b.as_str())
        );
    }

    /// A journal clear during an older registration round trip must not let
    /// that round trip alias a later same-account intent's revision.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_cleared_registration_journal_revision_cannot_alias_a_later_intent() {
        let token_a = token("a3");
        let token_b = token("b4");
        let last_token = Arc::new(std::sync::Mutex::new(None::<String>));
        let last_for_server = Arc::clone(&last_token);
        let a_in_flight = Arc::new(tokio::sync::Notify::new());
        let a_in_flight_for_server = Arc::clone(&a_in_flight);
        let release_a = Arc::new(tokio::sync::Notify::new());
        let release_a_for_server = Arc::clone(&release_a);
        let token_a_for_server = token_a.clone();
        let server = MockServer::start_async(Arc::new(move |request| {
            let last = Arc::clone(&last_for_server);
            let a_in_flight = Arc::clone(&a_in_flight_for_server);
            let release_a = Arc::clone(&release_a_for_server);
            let token_a = token_a_for_server.clone();
            Box::pin(async move {
                if request.method == "PUT" && request.path.ends_with("/push-token") {
                    let body: serde_json::Value =
                        serde_json::from_slice(&request.body).unwrap_or_default();
                    let token = body["deviceToken"].as_str().unwrap_or("").to_owned();
                    if token == token_a {
                        a_in_flight.notify_one();
                        release_a.notified().await;
                    }
                    *last.lock().expect("last token") = Some(token);
                }
                MockResponse::empty(204)
            })
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;
        let client = Arc::new(client);

        let first = {
            let client = Arc::clone(&client);
            let token = token_a.clone();
            tokio::spawn(async move {
                client
                    .set_push_registration("device-1", Some(push_input(&token)))
                    .await
            })
        };
        a_in_flight.notified().await;

        // An identity transition drops the local journal while A's round trip
        // is still in flight. Its revision must stay monotone so the later
        // same-account intent cannot reuse A's revision.
        client.clear_push_state_local().unwrap();
        let newer = client
            .set_push_registration("device-1", Some(push_input(&token_b)))
            .await
            .unwrap();
        assert!(newer.registration_ready, "the newer registration confirms");

        release_a.notify_one();
        let _ = first.await.expect("join first");

        assert_eq!(
            last_token.lock().expect("last token").as_deref(),
            Some(token_b.as_str()),
            "the cleared journal's old round trip must be reconciled to the newer token"
        );
        let status = client.push_status().unwrap();
        assert!(status.registration_ready);
        assert!(!status.sync_pending);
        assert_eq!(
            status
                .registration
                .map(|registration| registration.device_token_fingerprint),
            Some(token_fingerprint(&token_b))
        );
    }

    /// The focused Live Activity leg must keep its revision monotone across a
    /// journal clear as well.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_cleared_live_activity_journal_revision_cannot_alias_a_later_intent() {
        let token_a = token("a5");
        let token_b = token("b6");
        let route_a = "c".repeat(32);
        let route_b = "d".repeat(32);
        let last_token = Arc::new(std::sync::Mutex::new(None::<String>));
        let last_for_server = Arc::clone(&last_token);
        let a_in_flight = Arc::new(tokio::sync::Notify::new());
        let a_in_flight_for_server = Arc::clone(&a_in_flight);
        let release_a = Arc::new(tokio::sync::Notify::new());
        let release_a_for_server = Arc::clone(&release_a);
        let token_a_for_server = token_a.clone();
        let server = MockServer::start_async(Arc::new(move |request| {
            let last = Arc::clone(&last_for_server);
            let a_in_flight = Arc::clone(&a_in_flight_for_server);
            let release_a = Arc::clone(&release_a_for_server);
            let token_a = token_a_for_server.clone();
            Box::pin(async move {
                if request.method == "PUT" && request.path.ends_with("/live-activity") {
                    let body: serde_json::Value =
                        serde_json::from_slice(&request.body).unwrap_or_default();
                    let token = body["activityToken"].as_str().unwrap_or("").to_owned();
                    if token == token_a {
                        a_in_flight.notify_one();
                        release_a.notified().await;
                    }
                    *last.lock().expect("last token") = Some(token);
                }
                MockResponse::empty(204)
            })
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;
        let client = Arc::new(client);
        let binding_a = LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: route_a.clone(),
            activity_token: Some(token_a.clone()),
            started_at_unix_ms: 1_000,
        };
        let binding_b = LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: route_b.clone(),
            activity_token: Some(token_b.clone()),
            started_at_unix_ms: 1_000,
        };

        let first = {
            let client = Arc::clone(&client);
            tokio::spawn(async move {
                client
                    .set_live_activity_registration("device-1", "", Some(binding_a))
                    .await
            })
        };
        a_in_flight.notified().await;

        client.clear_push_state_local().unwrap();
        let newer = client
            .set_live_activity_registration("device-1", "", Some(binding_b))
            .await
            .unwrap();
        assert_eq!(
            newer
                .live_activity
                .as_ref()
                .map(|binding| binding.route_key.as_str()),
            Some(route_b.as_str()),
            "the newer binding confirms locally"
        );

        release_a.notify_one();
        let _ = first.await.expect("join first");

        assert_eq!(
            last_token.lock().expect("last token").as_deref(),
            Some(token_b.as_str()),
            "the cleared journal's old Live Activity round trip must be reconciled to the newer binding"
        );
        let status = client.push_status().unwrap();
        assert!(!status.sync_pending);
        assert!(status.last_error_code.is_none());
        assert_eq!(
            status
                .live_activity
                .map(|binding| binding.route_key)
                .as_deref(),
            Some(route_b.as_str())
        );
    }

    #[tokio::test]
    async fn reconcile_reloads_refreshed_session_credential_for_same_account() {
        let token_a = token("c1");
        let token_b = token("d2");
        let a_in_flight = Arc::new(tokio::sync::Notify::new());
        let release_a = Arc::new(tokio::sync::Notify::new());
        let old_revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let last_token = Arc::new(std::sync::Mutex::new(None::<String>));

        let a_in_flight_for_server = Arc::clone(&a_in_flight);
        let release_a_for_server = Arc::clone(&release_a);
        let old_revoked_for_server = Arc::clone(&old_revoked);
        let last_token_for_server = Arc::clone(&last_token);
        let token_a_for_server = token_a.clone();
        let server = MockServer::start_async(Arc::new(move |request| {
            let a_in_flight = Arc::clone(&a_in_flight_for_server);
            let release_a = Arc::clone(&release_a_for_server);
            let old_revoked = Arc::clone(&old_revoked_for_server);
            let last = Arc::clone(&last_token_for_server);
            let token_a = token_a_for_server.clone();
            Box::pin(async move {
                let auth = request
                    .headers
                    .get("authorization")
                    .map(String::as_str)
                    .unwrap_or("");
                if request.method == "PUT" && request.path.ends_with("/push-token") {
                    let body: serde_json::Value =
                        serde_json::from_slice(&request.body).unwrap_or_default();
                    let device_token = body["deviceToken"].as_str().unwrap_or("").to_owned();
                    if device_token == token_a && auth == "Bearer credential-1" {
                        a_in_flight.notify_one();
                        release_a.notified().await;
                        *last.lock().expect("last token") = Some(device_token);
                        return MockResponse::empty(204);
                    }
                    if old_revoked.load(Ordering::SeqCst) && auth == "Bearer credential-1" {
                        return MockResponse::json(
                            401,
                            &serde_json::json!({"error": "unauthenticated"}),
                        );
                    }
                    *last.lock().expect("last token") = Some(device_token);
                }
                MockResponse::empty(204)
            })
        }))
        .await;

        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;
        let client = Arc::new(client);

        let first = {
            let client = Arc::clone(&client);
            let input_a = push_input(&token_a);
            tokio::spawn(async move {
                client
                    .set_push_registration("device-1", Some(input_a))
                    .await
            })
        };
        a_in_flight.notified().await;

        // Same account refreshes/re-signs in with credential-2; credential-1 is
        // now revoked on Cloud.
        let mut state = load_state(&secrets).unwrap();
        state.active.as_mut().unwrap().credential = "credential-2".to_owned();
        client.save(&state).unwrap();
        old_revoked.store(true, Ordering::SeqCst);

        let newer = client
            .set_push_registration("device-1", Some(push_input(&token_b)))
            .await
            .unwrap();
        assert!(newer.registration_ready);
        assert!(newer.last_error_code.is_none());

        release_a.notify_one();
        let _ = first.await.expect("join first");

        assert_eq!(
            last_token.lock().expect("last token").as_deref(),
            Some(token_b.as_str()),
            "reconcile must re-assert the newest token using the refreshed credential"
        );
        let status = client.push_status().unwrap();
        assert!(status.registration_ready);
        assert!(!status.sync_pending);
        assert!(status.last_error_code.is_none());
    }

    #[tokio::test]
    async fn clear_push_state_local_drops_account_scope_when_journal_is_empty() {
        let server = MockServer::start(Arc::new(|_| MockResponse::empty(204))).await;
        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;

        client
            .set_push_registration("device-1", Some(push_input(&token("e3"))))
            .await
            .unwrap();
        client
            .set_push_registration("device-1", None)
            .await
            .unwrap();
        let before = load_state(&secrets).unwrap().push;
        assert!(before.is_empty());
        assert!(before.account_scope.is_some());

        client.clear_push_state_local().unwrap();
        let after = load_state(&secrets).unwrap().push;
        assert!(after.account_scope.is_none());
    }

    /// BUG-113: a Host-removal clear that matched Host A on its unlocked read
    /// must re-check under the journal lock. If focus switched to Host B while
    /// the clear was between its read and its locked mutation, the clear for A
    /// must neither drop B's binding nor send the DELETE that removes B's
    /// Cloud row.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn host_removal_does_not_clear_a_concurrently_installed_binding() {
        let requests = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let requests_for_server = Arc::clone(&requests);
        let server = MockServer::start(Arc::new(move |request| {
            requests_for_server
                .lock()
                .unwrap()
                .push((request.method.clone(), request.path.clone()));
            MockResponse::empty(204)
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, store) = client_with_gated_state(root.path(), &server).await;
        let client = Arc::new(client);
        let binding = |host: &str, route: &str, activity: &str| LiveActivityRegistrationInput {
            host_id: host.to_owned(),
            route_key: route.repeat(32),
            activity_token: Some(token(activity)),
            started_at_unix_ms: 1_000,
        };
        let bound = client
            .set_live_activity_registration("device-1", "", Some(binding("host-1", "a", "a1")))
            .await
            .unwrap();
        assert_eq!(
            bound
                .live_activity
                .as_ref()
                .map(|live| live.host_id.as_str()),
            Some("host-1")
        );
        requests.lock().unwrap().clear();

        // Pause the clear after its matching read has observed Host A.
        store.arm_load();
        let clear = {
            let client = Arc::clone(&client);
            tokio::spawn(async move {
                client
                    .clear_live_activity_for_host("device-1", "host-1")
                    .await
            })
        };
        store.await_load().await;

        // Does the paused clear already hold `account.lock`? A clear that
        // re-checks under the lock (fixed) does, so the focus switch cannot
        // interleave and is serialized after it. A clear that matched outside
        // the lock (bug) leaves the lock free, so the focus switch settles
        // entirely before the stale match is acted on.
        let probe = crate::security::device::ProfileLock::try_acquire(
            &client.instance.runtime_dir(),
            "account.lock",
        );
        let read_under_lock = probe.is_err();
        drop(probe);
        let switched;
        if read_under_lock {
            store.release_load();
            let _cleared = clear.await.unwrap().unwrap();
            switched = client
                .set_live_activity_registration("device-1", "", Some(binding("host-2", "b", "b2")))
                .await
                .unwrap();
        } else {
            // The user switched focus to Host B before the clear mutated.
            switched = client
                .set_live_activity_registration("device-1", "", Some(binding("host-2", "b", "b2")))
                .await
                .unwrap();
            store.release_load();
            let _cleared = clear.await.unwrap().unwrap();
        }
        assert_eq!(
            switched
                .live_activity
                .as_ref()
                .map(|live| live.host_id.as_str()),
            Some("host-2"),
            "the focus switch to Host B settles"
        );
        assert!(!switched.sync_pending);
        let final_status = client.push_status().unwrap();
        assert_eq!(
            final_status
                .live_activity
                .as_ref()
                .map(|live| live.host_id.as_str()),
            Some("host-2"),
            "Host A's removal must not drop the binding concurrently installed for Host B"
        );
        assert!(!final_status.sync_pending);
        assert!(final_status.last_error_code.is_none());
        let persisted = store.persisted_push();
        assert_eq!(
            persisted
                .live_activity
                .as_ref()
                .map(|live| live.host_id.as_str()),
            Some("host-2"),
            "the journal keeps Host B's binding"
        );
        assert!(!persisted.live_activity_pending);
        let sent = requests.lock().unwrap().clone();
        let last_put = sent
            .iter()
            .rposition(|(method, path)| {
                method == "PUT" && path == "/api/v1/devices/device-1/live-activity"
            })
            .expect("the focus switch's PUT is sent");
        assert!(
            !sent
                .iter()
                .skip(last_put + 1)
                .any(|(method, _)| method == "DELETE"),
            "Host A's clear must not send a DELETE that removes Host B's Cloud row after B's PUT: {sent:?}"
        );
    }

    /// BUG-112: Cloud's definitive `403 host_not_authorized` Live Activity
    /// refusal (BUG-022 fence) must drop the binding and settle as rejected,
    /// not stay pending as an authentication failure that every retry repeats.
    #[tokio::test]
    async fn host_not_authorized_live_activity_refusal_is_definitive_and_not_retried() {
        let requests = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let requests_for_server = Arc::clone(&requests);
        let server = MockServer::start(Arc::new(move |request| {
            requests_for_server
                .lock()
                .unwrap()
                .push((request.method.clone(), request.path.clone()));
            if request.path.ends_with("/live-activity") {
                MockResponse::json(
                    403,
                    &serde_json::json!({
                        "code": "host_not_authorized",
                        "error": "Host is not served by this node"
                    }),
                )
            } else {
                MockResponse::empty(204)
            }
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, _secrets) = client_with_state(root.path(), &server).await;
        let registered = client
            .set_push_registration("device-1", Some(push_input(&token("aa"))))
            .await
            .unwrap();
        assert!(registered.registration_ready);

        let binding = LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: "a".repeat(32),
            activity_token: Some(token("bb")),
            started_at_unix_ms: 1_000,
        };
        let status = client
            .set_live_activity_registration("device-1", "", Some(binding))
            .await
            .unwrap();
        assert!(
            !status.sync_pending,
            "a Host authorization refusal is definitive and must not stay pending"
        );
        assert_eq!(status.last_error_code.as_deref(), Some("rejected"));
        assert!(
            status.live_activity.is_none(),
            "the refused binding is dropped instead of retried"
        );
        assert!(
            status.registration_ready,
            "the alert-registration leg is unaffected by the refused Live Activity leg"
        );
        let before = requests.lock().unwrap().len();
        assert_eq!(before, 2);

        let retried = client.retry_push_registration("device-1").await.unwrap();
        assert_eq!(
            requests.lock().unwrap().len(),
            before,
            "a definitive refusal must not be re-sent by retry/Resume"
        );
        assert!(!retried.sync_pending);
        assert_eq!(retried.last_error_code.as_deref(), Some("rejected"));
        assert!(retried.live_activity.is_none());
        let persisted = load_state(&_secrets).unwrap().push;
        assert!(persisted.live_activity.is_none());
        assert!(!persisted.live_activity_pending);
        assert_eq!(persisted.live_activity_error.as_deref(), Some("rejected"));
    }

    /// BUG-112 counterpart on the alert-registration route, which shares the
    /// same response mapping: a `403 host_not_authorized` problem body is a
    /// definitive rejection, not a retryable authentication failure.
    #[tokio::test]
    async fn host_not_authorized_push_registration_refusal_is_definitive_and_not_retried() {
        let requests = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let requests_for_server = Arc::clone(&requests);
        let server = MockServer::start(Arc::new(move |request| {
            requests_for_server
                .lock()
                .unwrap()
                .push((request.method.clone(), request.path.clone()));
            if request.path.ends_with("/push-token") {
                MockResponse::json(
                    403,
                    &serde_json::json!({
                        "code": "host_not_authorized",
                        "error": "Host is not served by this node"
                    }),
                )
            } else {
                MockResponse::empty(204)
            }
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;

        let status = client
            .set_push_registration("device-1", Some(push_input(&token("ac"))))
            .await
            .unwrap();
        assert!(
            !status.sync_pending,
            "a Host authorization refusal is definitive and must not stay pending"
        );
        assert_eq!(status.last_error_code.as_deref(), Some("rejected"));
        assert!(
            status.registration.is_none(),
            "the refused registration is dropped instead of retried"
        );
        assert!(!status.registration_ready);
        let before = requests.lock().unwrap().len();
        assert_eq!(before, 1);

        let retried = client.retry_push_registration("device-1").await.unwrap();
        assert_eq!(
            requests.lock().unwrap().len(),
            before,
            "a definitive refusal must not be re-sent by retry/Resume"
        );
        assert!(!retried.sync_pending);
        assert_eq!(retried.last_error_code.as_deref(), Some("rejected"));
        assert!(retried.registration.is_none());
        let persisted = load_state(&secrets).unwrap().push;
        assert!(persisted.registration.is_none());
        assert!(!persisted.registration_pending);
        assert_eq!(persisted.registration_error.as_deref(), Some("rejected"));
    }

    /// BUG-111: the supersession re-arm must be durable. When the older
    /// in-flight registration request's future is dropped (process death or
    /// cancellation) after the newer intent settled locally, and that older
    /// request still lands on Cloud last, the journal must remember that the
    /// newest token still owes Cloud a reconciling PUT. After a restart the
    /// identical foreground republish must re-PUT instead of being a zero-
    /// request no-op, and must not claim ready while reconciliation is owed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_dropped_superseded_registration_round_trip_is_reconciled_after_restart() {
        let token_a = token("a7");
        let token_b = token("b8");
        let last_token = Arc::new(std::sync::Mutex::new(None::<String>));
        let last_for_server = Arc::clone(&last_token);
        let a_in_flight = Arc::new(tokio::sync::Notify::new());
        let a_in_flight_for_server = Arc::clone(&a_in_flight);
        let release_a = Arc::new(tokio::sync::Notify::new());
        let release_a_for_server = Arc::clone(&release_a);
        let a_landed = Arc::new(tokio::sync::Notify::new());
        let a_landed_for_server = Arc::clone(&a_landed);
        let requests = Arc::new(AtomicUsize::new(0));
        let requests_for_server = Arc::clone(&requests);
        let token_a_for_server = token_a.clone();
        let server = MockServer::start_async(Arc::new(move |request| {
            let last = Arc::clone(&last_for_server);
            let a_in_flight = Arc::clone(&a_in_flight_for_server);
            let release_a = Arc::clone(&release_a_for_server);
            let a_landed = Arc::clone(&a_landed_for_server);
            let requests = Arc::clone(&requests_for_server);
            let token_a = token_a_for_server.clone();
            Box::pin(async move {
                if request.method == "PUT" && request.path.ends_with("/push-token") {
                    requests.fetch_add(1, Ordering::SeqCst);
                    let body: serde_json::Value =
                        serde_json::from_slice(&request.body).unwrap_or_default();
                    let token = body["deviceToken"].as_str().unwrap_or("").to_owned();
                    if token == token_a {
                        // Hold the older request's application until the newer
                        // registration has already been applied and answered.
                        a_in_flight.notify_one();
                        release_a.notified().await;
                    }
                    let landed = token == token_a;
                    *last.lock().expect("last token") = Some(token);
                    if landed {
                        a_landed.notify_one();
                    }
                }
                MockResponse::empty(204)
            })
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;
        let client = Arc::new(client);

        // Older intent A (token T1) is in flight at Cloud.
        let first = {
            let client = Arc::clone(&client);
            let token = token_a.clone();
            tokio::spawn(async move {
                client
                    .set_push_registration("device-1", Some(push_input(&token)))
                    .await
            })
        };
        a_in_flight.notified().await;

        // Newer intent B (token T2) confirms locally while A is still open.
        let newer = client
            .set_push_registration("device-1", Some(push_input(&token_b)))
            .await
            .unwrap();
        assert!(
            newer.registration_ready,
            "the newer registration confirms locally while the older round trip is still tracked"
        );

        // The process dies / the older future is cancelled before A's response
        // is applied. Cloud still applies A's older payload last.
        first.abort();
        let _ = first.await;
        release_a.notify_one();
        a_landed.notified().await;
        assert_eq!(
            last_token.lock().expect("last token").as_deref(),
            Some(token_a.as_str()),
            "the abandoned older request landed on Cloud last"
        );

        // Restart: a fresh client over the same persisted journal has no
        // in-memory settlement callback for A, only the durable journal.
        let mut restarted =
            AccountClient::for_instance(Arc::clone(&client.instance), secrets.clone(), true, None)
                .await
                .unwrap();
        restarted.api = server.url();
        restarted.issuer = server.url().join("oidc").unwrap();
        let journal = load_state(&secrets).unwrap().push;
        assert_eq!(
            journal
                .registration
                .as_ref()
                .map(|registration| registration.device_token.as_str()),
            Some(token_b.as_str()),
            "the journal records the newest desired token"
        );
        let owed = restarted.push_status().unwrap();
        assert!(
            owed.sync_pending,
            "an abandoned older round trip leaves a durable reconciliation owed"
        );
        assert!(
            !owed.registration_ready,
            "readiness must not suppress local fallback while reconciliation is owed"
        );
        assert!(owed.last_error_code.is_none());

        // iOS re-registers APNs on activation and republishes the same T2.
        let before = requests.load(Ordering::SeqCst);
        let republished = restarted
            .set_push_registration("device-1", Some(push_input(&token_b)))
            .await
            .unwrap();
        assert_eq!(
            last_token.lock().expect("last token").as_deref(),
            Some(token_b.as_str()),
            "the identical republish must re-PUT and leave Cloud holding the newest token"
        );
        assert_eq!(
            requests.load(Ordering::SeqCst) - before,
            1,
            "exactly one reconciling PUT is issued"
        );
        assert!(republished.registration_ready);
        assert!(!republished.sync_pending);
        assert!(republished.last_error_code.is_none());
        let settled = load_state(&secrets).unwrap().push;
        assert!(!settled.registration_pending);
        assert!(!settled.registration_reconcile);
        assert_eq!(
            settled
                .registration
                .as_ref()
                .map(|registration| registration.device_token.as_str()),
            Some(token_b.as_str())
        );

        // Once reconciled, retries are a zero-request no-op again.
        let after = requests.load(Ordering::SeqCst);
        let retried = restarted.retry_push_registration("device-1").await.unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), after);
        assert!(retried.registration_ready);
        assert!(!retried.sync_pending);
    }

    /// BUG-111 symmetric Live Activity case: an older bind is abandoned before
    /// its settlement but lands on Cloud after the newer bind, so the durable
    /// journal owes a reconciling Live Activity PUT across restart.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_dropped_superseded_live_activity_round_trip_is_reconciled_after_restart() {
        let token_a = token("c9");
        let token_b = token("da");
        let route_a = "a".repeat(32);
        let route_b = "b".repeat(32);
        let last_token = Arc::new(std::sync::Mutex::new(None::<String>));
        let last_for_server = Arc::clone(&last_token);
        let a_in_flight = Arc::new(tokio::sync::Notify::new());
        let a_in_flight_for_server = Arc::clone(&a_in_flight);
        let release_a = Arc::new(tokio::sync::Notify::new());
        let release_a_for_server = Arc::clone(&release_a);
        let a_landed = Arc::new(tokio::sync::Notify::new());
        let a_landed_for_server = Arc::clone(&a_landed);
        let requests = Arc::new(AtomicUsize::new(0));
        let requests_for_server = Arc::clone(&requests);
        let token_a_for_server = token_a.clone();
        let server = MockServer::start_async(Arc::new(move |request| {
            let last = Arc::clone(&last_for_server);
            let a_in_flight = Arc::clone(&a_in_flight_for_server);
            let release_a = Arc::clone(&release_a_for_server);
            let a_landed = Arc::clone(&a_landed_for_server);
            let requests = Arc::clone(&requests_for_server);
            let token_a = token_a_for_server.clone();
            Box::pin(async move {
                if request.method == "PUT" && request.path.ends_with("/live-activity") {
                    requests.fetch_add(1, Ordering::SeqCst);
                    let body: serde_json::Value =
                        serde_json::from_slice(&request.body).unwrap_or_default();
                    let token = body["activityToken"].as_str().unwrap_or("").to_owned();
                    if token == token_a {
                        a_in_flight.notify_one();
                        release_a.notified().await;
                    }
                    let landed = token == token_a;
                    *last.lock().expect("last token") = Some(token);
                    if landed {
                        a_landed.notify_one();
                    }
                }
                MockResponse::empty(204)
            })
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;
        let client = Arc::new(client);
        let binding = |route: &str, activity: &str| LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: route.to_owned(),
            activity_token: Some(token(activity)),
            started_at_unix_ms: 1_000,
        };
        let binding_a = binding(&route_a, "c9");
        let binding_b = binding(&route_b, "da");

        let first = {
            let client = Arc::clone(&client);
            tokio::spawn(async move {
                client
                    .set_live_activity_registration("device-1", "", Some(binding_a))
                    .await
            })
        };
        a_in_flight.notified().await;

        let newer = client
            .set_live_activity_registration("device-1", "", Some(binding_b))
            .await
            .unwrap();
        assert_eq!(
            newer
                .live_activity
                .as_ref()
                .map(|live| live.route_key.as_str()),
            Some(route_b.as_str()),
            "the newer binding confirms locally"
        );

        // The older bind's future is dropped before its response is applied,
        // yet Cloud still applies the older binding last.
        first.abort();
        let _ = first.await;
        release_a.notify_one();
        a_landed.notified().await;
        assert_eq!(
            last_token.lock().expect("last token").as_deref(),
            Some(token_a.as_str()),
            "the abandoned older Live Activity request landed on Cloud last"
        );

        let mut restarted =
            AccountClient::for_instance(Arc::clone(&client.instance), secrets.clone(), true, None)
                .await
                .unwrap();
        restarted.api = server.url();
        restarted.issuer = server.url().join("oidc").unwrap();
        let owed = restarted.push_status().unwrap();
        assert!(
            owed.sync_pending,
            "an abandoned older Live Activity round trip leaves a durable reconciliation owed"
        );
        assert_eq!(
            owed.live_activity
                .as_ref()
                .map(|live| live.route_key.as_str()),
            Some(route_b.as_str())
        );
        assert!(owed.last_error_code.is_none());

        let before = requests.load(Ordering::SeqCst);
        let republished = restarted
            .set_live_activity_registration("device-1", "", Some(binding(&route_b, "da")))
            .await
            .unwrap();
        assert_eq!(
            last_token.lock().expect("last token").as_deref(),
            Some(token_b.as_str()),
            "the identical binding must re-PUT and leave Cloud holding the newest binding"
        );
        assert_eq!(
            requests.load(Ordering::SeqCst) - before,
            1,
            "exactly one reconciling Live Activity PUT is issued"
        );
        assert!(!republished.sync_pending);
        assert!(republished.last_error_code.is_none());
        assert_eq!(
            republished
                .live_activity
                .as_ref()
                .map(|live| live.route_key.as_str()),
            Some(route_b.as_str())
        );
        let settled = load_state(&secrets).unwrap().push;
        assert!(!settled.live_activity_pending);
        assert!(!settled.live_activity_reconcile);
        assert_eq!(
            settled
                .live_activity
                .as_ref()
                .map(|live| live.route_key.as_str()),
            Some(route_b.as_str())
        );

        let after = requests.load(Ordering::SeqCst);
        let retried = restarted.retry_push_registration("device-1").await.unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), after);
        assert!(!retried.sync_pending);
    }

    /// BUG-114: an in-flight flush settlement that loaded the pending journal
    /// before sign-out/revocation cleanup must not save its stale snapshot
    /// after the cleared journal and resurrect it. The clear must serialize on
    /// the same `account.lock` (waiting for the settlement and clearing after
    /// it), or fail closed instead of writing a cleared snapshot unsynchronized.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cleanup_during_an_in_flight_flush_settlement_does_not_resurrect_the_journal() {
        let server = MockServer::start(Arc::new(|_request| MockResponse::empty(204))).await;
        let root = tempfile::tempdir().unwrap();
        let (client, store) = client_with_gated_state(root.path(), &server).await;
        let client = Arc::new(client);
        let secrets: Arc<dyn SecretStore> = store.clone();
        client
            .set_push_registration("device-1", Some(push_input(&token("e4"))))
            .await
            .unwrap();

        // Put the journal back into the pending state a transport failure
        // leaves behind, so the next retry opens a flush and settles it.
        let mut state = load_state(&secrets).unwrap();
        assert!(!state.push.is_empty());
        state.push.registration_pending = true;
        client.save(&state).unwrap();

        // Pause the settlement after it loaded the pending journal (while it
        // holds `account.lock`) just before it saves the settled journal.
        store.arm_save();
        let retry = {
            let client = Arc::clone(&client);
            tokio::spawn(async move { client.retry_push_registration("device-1").await })
        };
        assert!(
            store.wait_for_save_attempts(1, Duration::from_secs(2)),
            "the flush settlement reaches its save and is paused there"
        );

        // Sign-out / revocation cleanup runs while the settlement is paused.
        // A lock-free clear spins ~2s on the held lock and then still saves
        // its cleared snapshot, after which the paused settlement overwrites
        // it with the stale registered journal. A serialized clear cannot save
        // until the settlement finishes.
        let cleanup = {
            let client = Arc::clone(&client);
            tokio::spawn(async move { client.cleanup_push_registration(Some("device-1")).await })
        };
        let cleared_while_settlement_paused =
            store.wait_for_save_attempts(2, Duration::from_millis(3_000));
        store.release_save();
        let _settled = retry.await.unwrap().unwrap();
        cleanup.await.unwrap().unwrap();

        let final_state = store.persisted_push();
        assert!(
            final_state.is_empty() && final_state.account_scope.is_none(),
            "the identity-reset journal clear must win over an in-flight flush settlement \
             (a second save happened while the settlement was paused: {cleared_while_settlement_paused}); \
             final journal: registration={} pending={} scope={:?}",
            final_state.registration.is_some(),
            final_state.registration_pending,
            final_state.account_scope,
        );
    }

    /// D-PUSH-1 / BUG-111: the older in-flight registration request is dropped
    /// BEFORE the newer request settles. The newer claim cannot clear the debt
    /// just because the older claim disappeared: its request may still land on
    /// Cloud last. The debt must survive a restart and heal on the next
    /// identical republish with one reconciling PUT.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_dropped_older_registration_round_trip_before_the_newer_settles_is_reconciled() {
        let token_a = token("a9");
        let token_b = token("ba");
        let last_token = Arc::new(std::sync::Mutex::new(None::<String>));
        let last_for_server = Arc::clone(&last_token);
        let a_in_flight = Arc::new(tokio::sync::Notify::new());
        let a_in_flight_for_server = Arc::clone(&a_in_flight);
        let release_a = Arc::new(tokio::sync::Notify::new());
        let release_a_for_server = Arc::clone(&release_a);
        let a_landed = Arc::new(tokio::sync::Notify::new());
        let a_landed_for_server = Arc::clone(&a_landed);
        let c2_applied = Arc::new(tokio::sync::Notify::new());
        let c2_applied_for_server = Arc::clone(&c2_applied);
        let release_c2 = Arc::new(tokio::sync::Notify::new());
        let release_c2_for_server = Arc::clone(&release_c2);
        let requests = Arc::new(AtomicUsize::new(0));
        let requests_for_server = Arc::clone(&requests);
        let t2_held = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let t2_held_for_server = Arc::clone(&t2_held);
        let token_a_for_server = token_a.clone();
        let server = MockServer::start_async(Arc::new(move |request| {
            let last = Arc::clone(&last_for_server);
            let a_in_flight = Arc::clone(&a_in_flight_for_server);
            let release_a = Arc::clone(&release_a_for_server);
            let a_landed = Arc::clone(&a_landed_for_server);
            let c2_applied = Arc::clone(&c2_applied_for_server);
            let release_c2 = Arc::clone(&release_c2_for_server);
            let requests = Arc::clone(&requests_for_server);
            let t2_held = Arc::clone(&t2_held_for_server);
            let token_a = token_a_for_server.clone();
            Box::pin(async move {
                if request.method == "PUT" && request.path.ends_with("/push-token") {
                    requests.fetch_add(1, Ordering::SeqCst);
                    let body: serde_json::Value =
                        serde_json::from_slice(&request.body).unwrap_or_default();
                    let token = body["deviceToken"].as_str().unwrap_or("").to_owned();
                    if token == token_a {
                        // Older request: hold its application at Cloud until
                        // after the newer request has settled locally.
                        a_in_flight.notify_one();
                        release_a.notified().await;
                        *last.lock().expect("last token") = Some(token);
                        a_landed.notify_one();
                        return MockResponse::empty(204);
                    }
                    if !t2_held.swap(true, Ordering::SeqCst) {
                        // First newer PUT: apply it at Cloud, then hold the
                        // response so the test can drop the older task before
                        // this newer claim settles.
                        *last.lock().expect("last token") = Some(token);
                        c2_applied.notify_one();
                        release_c2.notified().await;
                        return MockResponse::empty(204);
                    }
                    *last.lock().expect("last token") = Some(token);
                }
                MockResponse::empty(204)
            })
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;
        let client = Arc::new(client);

        let first = {
            let client = Arc::clone(&client);
            let token = token_a.clone();
            tokio::spawn(async move {
                client
                    .set_push_registration("device-1", Some(push_input(&token)))
                    .await
            })
        };
        a_in_flight.notified().await;

        let newer = {
            let client = Arc::clone(&client);
            let token = token_b.clone();
            tokio::spawn(async move {
                client
                    .set_push_registration("device-1", Some(push_input(&token)))
                    .await
            })
        };
        c2_applied.notified().await;

        // The older task is cancelled while its request is still held at Cloud
        // and before the newer claim has settled.
        first.abort();
        let _ = first.await;
        release_c2.notify_one();
        let newer_status = newer.await.unwrap().unwrap();
        assert!(
            newer_status.sync_pending,
            "the newer claim must not clear the debt just because the older claim was dropped"
        );
        assert!(
            !newer_status.registration_ready,
            "readiness must not be claimed while the dropped older request is unreconciled"
        );
        assert!(newer_status.last_error_code.is_none());
        let owed_journal = load_state(&secrets).unwrap().push;
        assert!(!owed_journal.registration_pending);
        assert!(
            owed_journal.registration_reconcile,
            "the durable reconcile debt stays armed after the newer claim settles"
        );

        // The dropped older request still reaches Cloud last, leaving the
        // stale token T1 there.
        release_a.notify_one();
        a_landed.notified().await;
        assert_eq!(
            last_token.lock().expect("last token").as_deref(),
            Some(token_a.as_str()),
            "the dropped older request landed on Cloud last"
        );

        // Restart: a fresh client over the same journal still owes the debt.
        let mut restarted =
            AccountClient::for_instance(Arc::clone(&client.instance), secrets.clone(), true, None)
                .await
                .unwrap();
        restarted.api = server.url();
        restarted.issuer = server.url().join("oidc").unwrap();
        let owed = restarted.push_status().unwrap();
        assert!(owed.sync_pending);
        assert!(!owed.registration_ready);
        assert!(owed.last_error_code.is_none());

        // The next identical foreground republish re-asserts T2 and clears the
        // debt with one fresh PUT.
        let before = requests.load(Ordering::SeqCst);
        let republished = restarted
            .set_push_registration("device-1", Some(push_input(&token_b)))
            .await
            .unwrap();
        assert_eq!(requests.load(Ordering::SeqCst) - before, 1);
        assert_eq!(
            last_token.lock().expect("last token").as_deref(),
            Some(token_b.as_str()),
            "Cloud must hold the newest token after the reconciling PUT"
        );
        assert!(republished.registration_ready);
        assert!(!republished.sync_pending);
        assert!(republished.last_error_code.is_none());
        let settled = load_state(&secrets).unwrap().push;
        assert!(!settled.registration_pending);
        assert!(!settled.registration_reconcile);

        // Steady state: a following retry is a zero-request no-op.
        let after = requests.load(Ordering::SeqCst);
        let retried = restarted.retry_push_registration("device-1").await.unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), after);
        assert!(retried.registration_ready);
        assert!(!retried.sync_pending);
    }

    /// D-PUSH-1 / BUG-111 Live Activity mirror: the older in-flight bind is
    /// dropped before the newer bind's claim settles. The debt must stay armed
    /// and a later identical bind must re-PUT once and clear it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_dropped_older_live_activity_round_trip_before_the_newer_settles_is_reconciled() {
        let token_a = token("a1");
        let token_b = token("b2");
        let route_a = "a".repeat(32);
        let route_b = "b".repeat(32);
        let last_token = Arc::new(std::sync::Mutex::new(None::<String>));
        let last_for_server = Arc::clone(&last_token);
        let a_in_flight = Arc::new(tokio::sync::Notify::new());
        let a_in_flight_for_server = Arc::clone(&a_in_flight);
        let release_a = Arc::new(tokio::sync::Notify::new());
        let release_a_for_server = Arc::clone(&release_a);
        let a_landed = Arc::new(tokio::sync::Notify::new());
        let a_landed_for_server = Arc::clone(&a_landed);
        let c2_applied = Arc::new(tokio::sync::Notify::new());
        let c2_applied_for_server = Arc::clone(&c2_applied);
        let release_c2 = Arc::new(tokio::sync::Notify::new());
        let release_c2_for_server = Arc::clone(&release_c2);
        let requests = Arc::new(AtomicUsize::new(0));
        let requests_for_server = Arc::clone(&requests);
        let t2_held = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let t2_held_for_server = Arc::clone(&t2_held);
        let token_a_for_server = token_a.clone();
        let server = MockServer::start_async(Arc::new(move |request| {
            let last = Arc::clone(&last_for_server);
            let a_in_flight = Arc::clone(&a_in_flight_for_server);
            let release_a = Arc::clone(&release_a_for_server);
            let a_landed = Arc::clone(&a_landed_for_server);
            let c2_applied = Arc::clone(&c2_applied_for_server);
            let release_c2 = Arc::clone(&release_c2_for_server);
            let requests = Arc::clone(&requests_for_server);
            let t2_held = Arc::clone(&t2_held_for_server);
            let token_a = token_a_for_server.clone();
            Box::pin(async move {
                if request.method == "PUT" && request.path.ends_with("/live-activity") {
                    requests.fetch_add(1, Ordering::SeqCst);
                    let body: serde_json::Value =
                        serde_json::from_slice(&request.body).unwrap_or_default();
                    let token = body["activityToken"].as_str().unwrap_or("").to_owned();
                    if token == token_a {
                        a_in_flight.notify_one();
                        release_a.notified().await;
                        *last.lock().expect("last token") = Some(token);
                        a_landed.notify_one();
                        return MockResponse::empty(204);
                    }
                    if !t2_held.swap(true, Ordering::SeqCst) {
                        *last.lock().expect("last token") = Some(token);
                        c2_applied.notify_one();
                        release_c2.notified().await;
                        return MockResponse::empty(204);
                    }
                    *last.lock().expect("last token") = Some(token);
                }
                MockResponse::empty(204)
            })
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;
        let client = Arc::new(client);
        let binding = |route: &str, activity: &str| LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: route.to_owned(),
            activity_token: Some(token(activity)),
            started_at_unix_ms: 1_000,
        };

        let first = {
            let client = Arc::clone(&client);
            let input = binding(&route_a, "a1");
            tokio::spawn(async move {
                client
                    .set_live_activity_registration("device-1", "", Some(input))
                    .await
            })
        };
        a_in_flight.notified().await;

        let newer = {
            let client = Arc::clone(&client);
            let input = binding(&route_b, "b2");
            tokio::spawn(async move {
                client
                    .set_live_activity_registration("device-1", "", Some(input))
                    .await
            })
        };
        c2_applied.notified().await;

        first.abort();
        let _ = first.await;
        release_c2.notify_one();
        let newer_status = newer.await.unwrap().unwrap();
        assert!(
            newer_status.sync_pending,
            "the newer Live Activity claim must not clear the debt after the older claim was dropped"
        );
        assert_eq!(
            newer_status
                .live_activity
                .as_ref()
                .map(|live| live.route_key.as_str()),
            Some(route_b.as_str())
        );
        assert!(newer_status.last_error_code.is_none());
        let owed_journal = load_state(&secrets).unwrap().push;
        assert!(!owed_journal.live_activity_pending);
        assert!(owed_journal.live_activity_reconcile);

        release_a.notify_one();
        a_landed.notified().await;
        assert_eq!(
            last_token.lock().expect("last token").as_deref(),
            Some(token_a.as_str()),
            "the dropped older Live Activity request landed on Cloud last"
        );

        let mut restarted =
            AccountClient::for_instance(Arc::clone(&client.instance), secrets.clone(), true, None)
                .await
                .unwrap();
        restarted.api = server.url();
        restarted.issuer = server.url().join("oidc").unwrap();
        let owed = restarted.push_status().unwrap();
        assert!(owed.sync_pending);
        assert_eq!(
            owed.live_activity
                .as_ref()
                .map(|live| live.route_key.as_str()),
            Some(route_b.as_str())
        );
        assert!(owed.last_error_code.is_none());

        let before = requests.load(Ordering::SeqCst);
        let republished = restarted
            .set_live_activity_registration("device-1", "", Some(binding(&route_b, "b2")))
            .await
            .unwrap();
        assert_eq!(requests.load(Ordering::SeqCst) - before, 1);
        assert_eq!(
            last_token.lock().expect("last token").as_deref(),
            Some(token_b.as_str()),
            "Cloud must hold the newest activity binding after the reconciling PUT"
        );
        assert!(!republished.sync_pending);
        assert!(republished.last_error_code.is_none());
        let settled = load_state(&secrets).unwrap().push;
        assert!(!settled.live_activity_pending);
        assert!(!settled.live_activity_reconcile);

        let after = requests.load(Ordering::SeqCst);
        let retried = restarted.retry_push_registration("device-1").await.unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), after);
        assert!(!retried.sync_pending);
    }

    /// D-PUSH-2 / BUG-113: the Host-removal Live Activity clear must arm the
    /// durable reconcile debt when an older in-flight bind for the removed Host
    /// is still outstanding (alive or dropped). Otherwise that older PUT could
    /// re-create the removed Host's Cloud binding after the clear's DELETE
    /// while the local journal is None + settled and re-issuing the clear is a
    /// no-op. With the debt armed, re-issuing the same clear (or retry) sends
    /// another DELETE and heals Cloud even after a restart.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_dropped_older_live_activity_bind_for_a_removed_host_is_reconciled_after_clear() {
        let token_a = token("ca");
        let route_a = "c".repeat(32);
        let a_in_flight = Arc::new(tokio::sync::Notify::new());
        let a_in_flight_for_server = Arc::clone(&a_in_flight);
        let release_a = Arc::new(tokio::sync::Notify::new());
        let release_a_for_server = Arc::clone(&release_a);
        let a_landed = Arc::new(tokio::sync::Notify::new());
        let a_landed_for_server = Arc::clone(&a_landed);
        let deletes = Arc::new(AtomicUsize::new(0));
        let deletes_for_server = Arc::clone(&deletes);
        let last_action = Arc::new(std::sync::Mutex::new(None::<String>));
        let last_for_server = Arc::clone(&last_action);
        let server = MockServer::start_async(Arc::new(move |request| {
            let a_in_flight = Arc::clone(&a_in_flight_for_server);
            let release_a = Arc::clone(&release_a_for_server);
            let a_landed = Arc::clone(&a_landed_for_server);
            let deletes = Arc::clone(&deletes_for_server);
            let last = Arc::clone(&last_for_server);
            Box::pin(async move {
                if request.method == "PUT" && request.path.ends_with("/live-activity") {
                    // Hold the older bind's application at Cloud; it lands
                    // only when released, potentially after the clear's DELETE.
                    a_in_flight.notify_one();
                    release_a.notified().await;
                    *last.lock().expect("last action") = Some("PUT:host-1".to_owned());
                    a_landed.notify_one();
                } else if request.method == "DELETE" && request.path.ends_with("/live-activity") {
                    deletes.fetch_add(1, Ordering::SeqCst);
                    *last.lock().expect("last action") = Some("DELETE".to_owned());
                }
                MockResponse::empty(204)
            })
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let (client, secrets) = client_with_state(root.path(), &server).await;
        let client = Arc::new(client);
        let binding = LiveActivityRegistrationInput {
            host_id: "host-1".to_owned(),
            route_key: route_a,
            activity_token: Some(token_a),
            started_at_unix_ms: 1_000,
        };

        let older = {
            let client = Arc::clone(&client);
            tokio::spawn(async move {
                client
                    .set_live_activity_registration("device-1", "", Some(binding))
                    .await
            })
        };
        a_in_flight.notified().await;

        // Host removal drops the in-flight bind task before it settles. Its
        // Cloud request is still held and can land after the clear's DELETE.
        older.abort();
        let _ = older.await;
        let cleared = client
            .clear_live_activity_for_host("device-1", "host-1")
            .await
            .unwrap();
        assert!(
            cleared.live_activity.is_none(),
            "the removed Host's binding is cleared locally"
        );
        assert!(
            cleared.sync_pending,
            "the clear must arm the durable reconcile debt while the older bind may still land"
        );
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            1,
            "the clear sends its DELETE once"
        );
        let owed_journal = load_state(&secrets).unwrap().push;
        assert!(owed_journal.live_activity.is_none());
        assert!(!owed_journal.live_activity_pending);
        assert!(owed_journal.live_activity_reconcile);

        // The dropped older PUT lands last and re-creates the removed Host's
        // binding on Cloud while the local journal says None + settled.
        release_a.notify_one();
        a_landed.notified().await;
        assert_eq!(
            last_action.lock().expect("last action").as_deref(),
            Some("PUT:host-1"),
            "the older bind landed on Cloud after the clear's DELETE"
        );

        // Restart: the debt is durable, and re-issuing the same Host-removal
        // clear is no longer a no-op: it sends a fresh DELETE and heals Cloud.
        let mut restarted =
            AccountClient::for_instance(Arc::clone(&client.instance), secrets.clone(), true, None)
                .await
                .unwrap();
        restarted.api = server.url();
        restarted.issuer = server.url().join("oidc").unwrap();
        let owed = restarted.push_status().unwrap();
        assert!(owed.sync_pending);
        assert!(owed.live_activity.is_none());
        assert!(owed.last_error_code.is_none());

        let healed = restarted
            .clear_live_activity_for_host("device-1", "host-1")
            .await
            .unwrap();
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            2,
            "re-issuing the same clear must re-DELETE while reconciliation is owed"
        );
        assert_eq!(
            last_action.lock().expect("last action").as_deref(),
            Some("DELETE")
        );
        assert!(!healed.sync_pending);
        assert!(healed.live_activity.is_none());
        assert!(healed.last_error_code.is_none());
        let settled = load_state(&secrets).unwrap().push;
        assert!(!settled.live_activity_reconcile);
        assert!(!settled.live_activity_pending);
        assert!(settled.live_activity.is_none());

        // Steady state after healing: another retry/clear sends nothing.
        let after = deletes.load(Ordering::SeqCst);
        let retried = restarted.retry_push_registration("device-1").await.unwrap();
        assert_eq!(deletes.load(Ordering::SeqCst), after);
        assert!(!retried.sync_pending);
    }
}
