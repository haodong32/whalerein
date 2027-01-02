//! `session/request_permission` state machine.
//!
//! Each pending permission owns one upstream JSON-RPC request id. Resolution is
//! a compare-and-swap against the guard and version the Host showed the owner:
//! exactly one reply ever wins, and a second submission is reported as a
//! conflict instead of racing the agent. Unresolved requests are settled with
//! the `cancelled` outcome when their turn ends, when they expire, or when the
//! connection goes away, so an agent is never left waiting forever.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest as _, Sha256};

use whalerein_hub::types::{ApprovalRequest, Decision, NativeSessionId, NativeTurnId, RejectCode};

use crate::protocol::{PermissionOption, PermissionOutcome};
use crate::transport::now_unix_ms;

/// How long a permission stays answerable. A day is generous for an owner who
/// stepped away and short enough that a stale prompt never blocks a turn.
pub const DEFAULT_APPROVAL_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Approval identity domain, versioned so a digest never collides with another
/// adapter's guard.
const APPROVAL_DOMAIN: &str = "whalerein/acp/approval/v1";

/// Native identity domain for one pending permission.
const APPROVAL_ID_DOMAIN: &str = "whalerein/acp/approval-id/v1";

/// One resolved permission and the reply the transport must write.
#[derive(Clone, Debug)]
pub struct Resolution {
    pub upstream_id: Value,
    pub outcome: PermissionOutcome,
    pub native_id: String,
    pub session: NativeSessionId,
}

/// Why one permission resolution did not succeed.
#[derive(Clone, Debug)]
pub enum ResolveFailure {
    /// The entry was missing, mismatched, or unsupported; no wire reply is
    /// required.
    Rejected(RejectCode),
    /// The entry expired before the owner answered; the caller must still send
    /// the returned `cancelled` resolution so the agent is not left waiting.
    Expired(Resolution),
}

struct Pending {
    upstream_id: Value,
    request: ApprovalRequest,
    options: Vec<PermissionOption>,
}

pub struct ApprovalRegistry {
    pending: Mutex<HashMap<String, Pending>>,
    sequence: AtomicI64,
}

impl Default for ApprovalRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ApprovalRegistry {
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            sequence: AtomicI64::new(1),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Pending>> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Record one agent permission request and return its Hub-facing form.
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &self,
        session: &str,
        turn: Option<&str>,
        tool_name: &str,
        call_id: &str,
        reason: &str,
        options: Vec<PermissionOption>,
        upstream_id: Value,
        ttl: Duration,
    ) -> ApprovalRequest {
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        let version = sequence.max(1);
        let native_id = format!(
            "{APPROVAL_ID_DOMAIN}:{}",
            hex::encode(Sha256::digest(
                format!("{session}\0{call_id}\0{version}").as_bytes()
            ))
        );
        let now = now_unix_ms();
        let expires_at_unix_ms = now.saturating_add(ttl.as_millis().min(i64::MAX as u128) as i64);
        let request = ApprovalRequest {
            native_id: native_id.clone(),
            session: NativeSessionId(session.to_string()),
            turn: turn.map(|turn| NativeTurnId(turn.to_string())),
            tool_name: crate::history::clamp_text(tool_name.to_string()),
            call_id: call_id.to_string(),
            reason: crate::history::clamp_text(reason.to_string()),
            version,
            expires_at_unix_ms,
            native_guard: native_guard(session, call_id, &native_id, version),
        };
        self.lock().insert(
            native_id,
            Pending {
                upstream_id,
                request: request.clone(),
                options,
            },
        );
        request
    }

    /// Every unexpired pending permission, optionally scoped to one session.
    pub fn snapshot(&self, session: Option<&NativeSessionId>) -> Vec<ApprovalRequest> {
        let now = now_unix_ms();
        let pending = self.lock();
        let mut requests: Vec<ApprovalRequest> = pending
            .values()
            .filter(|entry| {
                entry.request.expires_at_unix_ms > now
                    && session.is_none_or(|session| entry.request.session == *session)
            })
            .map(|entry| entry.request.clone())
            .collect();
        requests.sort_by(|left, right| {
            left.version
                .cmp(&right.version)
                .then_with(|| left.native_id.cmp(&right.native_id))
        });
        requests
    }

    /// Resolve exactly once. A repeated or stale submission is a conflict; an
    /// expired entry returns its cancellation resolution so the caller can
    /// settle the blocked agent before reporting `RejectCode::Expired`.
    pub fn resolve(
        &self,
        request: &ApprovalRequest,
        decision: Decision,
    ) -> Result<Resolution, ResolveFailure> {
        let mut pending = self.lock();
        let entry = pending
            .get(&request.native_id)
            .ok_or(ResolveFailure::Rejected(RejectCode::Conflict))?;
        // The guard and the version are the CAS precondition: a request the Host
        // never issued (or a stale view of one) can never settle this entry.
        if entry.request.native_guard != request.native_guard
            || entry.request.version != request.version
        {
            return Err(ResolveFailure::Rejected(RejectCode::Conflict));
        }
        if entry.request.expires_at_unix_ms <= now_unix_ms() {
            if let Some(cancelled) = drain_one(&mut pending, &request.native_id) {
                return Err(ResolveFailure::Expired(cancelled));
            }
            return Err(ResolveFailure::Rejected(RejectCode::Expired));
        }
        let outcome = match decision {
            Decision::Approve => select_option(&entry.options, &["allow_once", "allow_always"])
                .map_err(ResolveFailure::Rejected)?,
            Decision::Reject => select_option(&entry.options, &["reject_once", "reject_always"])
                .unwrap_or(PermissionOutcome::Cancelled),
        };
        let entry = pending
            .remove(&request.native_id)
            .ok_or(ResolveFailure::Rejected(RejectCode::Conflict))?;
        Ok(Resolution {
            upstream_id: entry.upstream_id,
            outcome,
            native_id: entry.request.native_id,
            session: entry.request.session,
        })
    }

    /// Drop every entry whose TTL elapsed and return a `cancelled` resolution
    /// for each so the caller can unblock the agent and notify watchers.
    pub fn prune_expired(&self) -> Vec<Resolution> {
        let now = now_unix_ms();
        let mut pending = self.lock();
        let expired: Vec<String> = pending
            .iter()
            .filter(|(_, entry)| entry.request.expires_at_unix_ms <= now)
            .map(|(native_id, _)| native_id.clone())
            .collect();
        expired
            .iter()
            .filter_map(|native_id| drain_one(&mut pending, native_id))
            .collect()
    }

    /// Drop and return every pending permission of one session. The transport
    /// replies `cancelled` for each returned id.
    pub fn drain_session(&self, session: &NativeSessionId) -> Vec<Resolution> {
        let mut pending = self.lock();
        let ids: Vec<String> = pending
            .values()
            .filter(|entry| entry.request.session == *session)
            .map(|entry| entry.request.native_id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| drain_one(&mut pending, &id))
            .collect()
    }

    /// Drop and return every pending permission on this connection.
    pub fn drain_all(&self) -> Vec<Resolution> {
        let mut pending = self.lock();
        let ids: Vec<String> = pending.keys().cloned().collect();
        ids.into_iter()
            .filter_map(|id| drain_one(&mut pending, &id))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        self.lock().clear();
    }
}

fn drain_one(pending: &mut HashMap<String, Pending>, id: &str) -> Option<Resolution> {
    let entry = pending.remove(id)?;
    Some(Resolution {
        upstream_id: entry.upstream_id,
        outcome: PermissionOutcome::Cancelled,
        native_id: entry.request.native_id,
        session: entry.request.session,
    })
}

/// Pick the first option whose kind appears first in `preference`.
fn select_option(
    options: &[PermissionOption],
    preference: &[&str],
) -> Result<PermissionOutcome, RejectCode> {
    for kind in preference {
        if let Some(option) = options
            .iter()
            .find(|option| option.kind_name() == *kind && option.option_id().is_some())
        {
            if let Some(option_id) = option.option_id() {
                return Ok(PermissionOutcome::Selected {
                    option_id: option_id.to_string(),
                });
            }
        }
    }
    Err(RejectCode::Conflict)
}

/// Digest binding one approval to the exact native request the owner reviewed.
pub fn native_guard(session: &str, call_id: &str, native_id: &str, version: i64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(APPROVAL_DOMAIN.as_bytes());
    hasher.update([0u8]);
    for field in [session, call_id, native_id] {
        hasher.update(field.as_bytes());
        hasher.update([0u8]);
    }
    hasher.update(version.to_string().as_bytes());
    hex::encode(hasher.finalize())
}
