//! Commands, queue operations, messaging, approvals and questions.

use super::*;
use crate::commands::RecoveredCommand;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AuthorityDelivery {
    Fresh,
    Stale,
}

/// Signed validity window of a relayed Host authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AuthorityWindow {
    pub issued_at_unix_ms: i64,
    pub expires_at_unix_ms: i64,
}

/// Renew a staged authority after this share of its signed lifetime.
pub(super) const AUTHORITY_RENEWAL_PERCENT: i64 = 70;

/// Remaining signed validity below which a renewal must complete before the
/// channel continues. The Host refuses a `proof_expected` dispatch once the
/// staged permit expires, so the caller waits instead of racing the deadline.
pub(super) const AUTHORITY_EXPIRY_MARGIN_MS: i64 = 5_000;

/// The Cloud-signed authority fetched for one channel handshake.
///
/// `raw` is the exact serialized `ScopedAuthority` bytes Central signed; they
/// travel in `ChannelHello.scoped_authority` so the Host can stage the permit
/// atomically with SIGMA-I message 1 and verify the in-band session proof
/// against its `session_proof_public_key`. `window` is the signed validity
/// window mirrored from that same message.
pub(super) struct HandshakeAuthority {
    pub raw: Vec<u8>,
    pub window: AuthorityWindow,
    /// App-session proof key resolved from the same managed session, before
    /// message 1. A managed session always carries one; resolving it here is
    /// what makes "managed" a single decision instead of a race between the
    /// Core session and the Access client's fallback credential.
    pub proof_key: crate::access::http::SessionProofKey,
}

/// A settled channel together with the transport it was negotiated on.
///
/// `connection`/`prepared` are `None` on the test-only legacy HTTP query lane,
/// which has no WebSocket transport to attach to.
pub(crate) struct EnsuredChannel<T> {
    pub connection: Option<std::sync::Arc<crate::connection::HostConnection>>,
    pub prepared: Option<T>,
    pub channel: crate::security::SecureChannel,
}

/// A fetched authority retained until its renewal instant.
#[derive(Clone)]
pub(super) struct CachedAuthority {
    /// Earliest instant a renewal is due (70% of the signed lifetime).
    renew_after: i64,
    issued_at_unix_ms: i64,
    expires_at_unix_ms: i64,
    /// The signed bytes to carry in message 1.
    raw: Vec<u8>,
}

impl CachedAuthority {
    fn window(&self) -> AuthorityWindow {
        AuthorityWindow {
            issued_at_unix_ms: self.issued_at_unix_ms,
            expires_at_unix_ms: self.expires_at_unix_ms,
        }
    }
}

/// How a reused channel must treat the authority it staged in message 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AuthorityRenewal {
    /// Comfortably valid and not yet due.
    None,
    /// Past 70% of the signed lifetime: refresh without blocking the caller.
    Background,
    /// Expired or inside the expiry margin: wait for the renewal.
    Blocking,
}

/// Removes the per `(session, host)` single-flight marker when the background
/// renewal task ends, however it ends.
pub(super) struct AuthorityRenewalGuard {
    renewals: Arc<Mutex<std::collections::HashSet<String>>>,
    key: String,
}

impl Drop for AuthorityRenewalGuard {
    fn drop(&mut self) {
        let mut renewals = self
            .renewals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        renewals.remove(&self.key);
    }
}

impl Core {
    pub(super) fn outbound_envelope_bytes(&self, host_id: &str) -> u64 {
        let local = self.transport_budget().envelope_bytes;
        self.runtime
            .host_receive(host_id)
            .map_or(local, |peer| local.min(peer.envelope_bytes))
    }

    #[cfg(test)]
    pub(super) async fn command_service(&self) -> CoreResult<CommandService> {
        self.command_service_for_session(self.cloud_session_id()?.as_deref())
            .await
    }

    pub(super) async fn command_service_for_session(
        &self,
        expected: Option<&str>,
    ) -> CoreResult<CommandService> {
        let access = Arc::new(self.access_client().await?);
        if access.cloud_session_id() != expected {
            return Err(CoreError::AuthenticationRequired);
        }
        let mut service = CommandService::new(access, self.cache()?)
            .with_transport_budget(self.transport_budget())
            .with_admission(
                self.config_store(),
                self.options.data_dir.clone(),
                self.options.secrets.clone(),
            );
        // Query replies and command notices are routed by the one shared Host
        // connection owner for this Core instance. A watch or sibling command
        // keeps its separate waiter without displacing the connection.
        #[cfg(test)]
        if self
            .legacy_http_queries
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(service);
        }
        service = service.with_connections(self.connections.clone());
        Ok(service)
    }

    /// Resolve a Host that the current Access listing still advertises.
    #[cfg(test)]
    async fn live_authorized_host(&self, host_id: &str) -> CoreResult<String> {
        if host_id.trim().is_empty() {
            return Err(CoreError::InvalidInput("Host identity missing".into()));
        }
        if self
            .hosts()
            .await?
            .iter()
            .any(|host| host.host_id == host_id)
        {
            Ok(host_id.to_owned())
        } else {
            Err(CoreError::NotFound("Host is not authorized".into()))
        }
    }

    pub(super) fn confirmed_host_fingerprint(&self, host_id: &str) -> CoreResult<String> {
        let config = self.require_config()?;
        let pin = if host_id == config.host_id {
            config.host_fingerprint
        } else {
            // Each additional Host must have its own explicitly confirmed pin.
            config.host_fingerprints.get(host_id).cloned()
        };
        pin.ok_or_else(|| {
            CoreError::Conflict("Host fingerprint is missing; explicit pairing is required".into())
        })
    }

    /// The Host-owned grant identity bound to `host_id`, when the profile
    /// carries one. Absent means a legacy pairing and is not an error.
    #[cfg(test)]
    fn confirmed_host_grant_id(&self, host_id: &str) -> Option<String> {
        self.current_config()?
            .host_grant_id_for(host_id)
            .map(str::to_owned)
    }

    /// Access can refuse a connection while its Access policy source is
    /// unreachable. Resolve a refusal against the authority that owns the grant.
    pub(crate) async fn wait_host_transport(
        &self,
        host_id: &str,
        connection: &crate::connection::HostConnection,
        cancellation: &Cancellation,
    ) -> CoreResult<()> {
        match connection.wait_ready(cancellation).await {
            Err(CoreError::Unauthorized) => {
                self.access_client()
                    .await?
                    .host_authority(host_id)
                    .await
                    .map_err(CoreError::from)?;
                Err(CoreError::Unavailable(
                    "Access has not admitted the authorized Device".into(),
                ))
            }
            result => result,
        }
    }

    /// A new managed App session may reach Access before its first
    /// signed Host authority arrives. Retry only an explicit Access refusal
    /// while Access still confirms the exact Host grant.
    pub(crate) async fn ready_host_transport<T>(
        &self,
        host_id: &str,
        regional: Option<crate::account::native::RegionalSession>,
        cancellation: &Cancellation,
        prepare: impl Fn(&Arc<crate::connection::HostConnection>) -> T,
    ) -> CoreResult<(Arc<crate::connection::HostConnection>, T)> {
        let expected = self.cloud_session_id()?;
        let connection = self.host_connection_with(host_id, regional.clone()).await?;
        let prepared = prepare(&connection);
        let Some(regional) = regional else {
            self.wait_host_transport(host_id, &connection, cancellation)
                .await?;
            return Ok((connection, prepared));
        };
        match connection.wait_ready(cancellation).await {
            Ok(()) => return Ok((connection, prepared)),
            Err(CoreError::Unauthorized) => {}
            Err(error) => return Err(error),
        }
        drop(prepared);
        let pending = async {
            let mut delays = [250, 500, 1000, 2000, 3000].into_iter();
            loop {
                if self.cloud_session_id()? != expected {
                    return Err(CoreError::AuthenticationRequired);
                }
                self.check_managed_host_authority(host_id, regional.clone())
                    .await?;
                let Some(delay) = delays.next() else {
                    return Err(CoreError::Unavailable(
                        "waiting for the Hub to receive this Device's Access authorization".into(),
                    ));
                };
                tokio::time::sleep(Duration::from_millis(delay)).await;
                if self.cloud_session_id()? != expected {
                    return Err(CoreError::AuthenticationRequired);
                }
                let connection = self
                    .host_connection_with(host_id, Some(regional.clone()))
                    .await?;
                let prepared = prepare(&connection);
                match connection.wait_ready(cancellation).await {
                    Ok(()) if self.cloud_session_id()? == expected => {
                        return Ok((connection, prepared));
                    }
                    Ok(()) => return Err(CoreError::AuthenticationRequired),
                    Err(CoreError::Unauthorized) => continue,
                    Err(error) => return Err(error),
                }
            }
        };
        tokio::select! {
            _ = cancellation.cancelled() => Err(CoreError::Cancelled),
            result = tokio::time::timeout(Duration::from_secs(9), pending) => {
                result.unwrap_or_else(|_| Err(CoreError::Unavailable(
                    "waiting for the Hub to receive this Device's Access authorization".into(),
                )))
            }
        }
    }

    /// Decide whether a cached authority delivery is still before its renewal
    /// instant.
    ///
    /// The cache is not tied to the client WebSocket generation: a transport
    /// reconnect keeps the Hub-held channel and its staged permit. Real
    /// invalidation (`HostPresence { online: false }`, revocation, logout)
    /// clears the entry explicitly.
    pub(super) fn authority_delivery_state(renew_after: i64, now: i64) -> AuthorityDelivery {
        if now < renew_after {
            AuthorityDelivery::Fresh
        } else {
            AuthorityDelivery::Stale
        }
    }

    /// The instant at which a staged authority must be refreshed: 70% of its
    /// signed lifetime after issuance. A 60s authority renews at ~42s, which
    /// leaves a comfortable margin before the Host's own expiry gate.
    pub(super) fn authority_renewal_instant(
        issued_at_unix_ms: i64,
        expires_at_unix_ms: i64,
    ) -> i64 {
        if expires_at_unix_ms <= issued_at_unix_ms {
            // Defensive: an empty or inverted window is already stale. It must
            // never schedule a renewal part-way between an impossible window;
            // validation rejects it before production reaches this helper.
            return expires_at_unix_ms;
        }
        let lifetime = expires_at_unix_ms - issued_at_unix_ms;
        issued_at_unix_ms.saturating_add(lifetime.saturating_mul(AUTHORITY_RENEWAL_PERCENT) / 100)
    }

    /// How a reused channel must treat the authority it staged in message 1.
    ///
    /// A channel outlives the 60s permit by orders of magnitude, so the cached
    /// authority, not the channel, decides when a renewal is due.
    pub(super) fn authority_renewal_decision(
        window: AuthorityWindow,
        now: i64,
    ) -> AuthorityRenewal {
        // An expired or nearly expired permit cannot authorize the next
        // `proof_expected` dispatch, so the caller must wait for the renewal.
        if window.expires_at_unix_ms.saturating_sub(now) <= AUTHORITY_EXPIRY_MARGIN_MS {
            return AuthorityRenewal::Blocking;
        }
        let renew_after =
            Self::authority_renewal_instant(window.issued_at_unix_ms, window.expires_at_unix_ms);
        if now >= renew_after {
            AuthorityRenewal::Background
        } else {
            AuthorityRenewal::None
        }
    }

    /// Validate one signed authority window and return its renewal instant.
    ///
    /// An authority must carry a strictly positive signed lifetime
    /// (`issued_at < expires_at`) and must not already be expired. An empty
    /// (`issued_at == expires_at`) or inverted window is malformed and is
    /// rejected as protocol-incompatible, not as an ordinary expiry. A future
    /// `issued_at` is tolerated for clock skew while the window itself remains
    /// well-formed and unexpired.
    pub(super) fn validate_authority_window(window: AuthorityWindow, now: i64) -> CoreResult<i64> {
        if window.issued_at_unix_ms >= window.expires_at_unix_ms {
            return Err(CoreError::ProtocolIncompatible);
        }
        if window.expires_at_unix_ms <= now {
            return Err(CoreError::AuthenticationRequired);
        }
        Ok(Self::authority_renewal_instant(
            window.issued_at_unix_ms,
            window.expires_at_unix_ms,
        ))
    }

    fn authority_delivery_lock(&self, key: &str, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .authority_delivery_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let prefix = format!("{session_id}|");
        locks.retain(|existing, lock| existing.starts_with(&prefix) || Arc::strong_count(lock) > 1);
        locks
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// The cached authority when a new handshake can reuse it: still before its
    /// renewal instant and comfortably before its signed expiry.
    fn reusable_authority(&self, key: &str, now: i64) -> Option<(Vec<u8>, AuthorityWindow)> {
        let cached = self.cached_authority(key)?;
        // A *new* handshake must have enough signed validity left to finish:
        // the Host re-checks `expires > now` when it verifies message 3, so a
        // permit that expires mid-handshake would fail a slow but valid connect.
        // The 70% renewal rule stays for established channels only.
        let handshake_headroom = Self::authority_handshake_headroom();
        match Self::authority_delivery_state(cached.renew_after, now) {
            AuthorityDelivery::Fresh
                if cached.expires_at_unix_ms.saturating_sub(now) > handshake_headroom =>
            {
                let window = cached.window();
                Some((cached.raw, window))
            }
            // Past the renewal instant the next reuse triggers a background
            // renewal; until then a fresh fetch keeps the new channel honest.
            AuthorityDelivery::Fresh | AuthorityDelivery::Stale => None,
        }
    }

    /// Read the cached authority for `key`.
    fn cached_authority(&self, key: &str) -> Option<CachedAuthority> {
        self.authority_deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(key)
            .cloned()
    }

    fn store_authority(
        &self,
        key: &str,
        session_id: &str,
        raw: &[u8],
        window: AuthorityWindow,
        now: i64,
    ) -> CoreResult<()> {
        let renew_after = Self::validate_authority_window(window, now)?;
        let cached = CachedAuthority {
            renew_after,
            issued_at_unix_ms: window.issued_at_unix_ms,
            expires_at_unix_ms: window.expires_at_unix_ms,
            raw: raw.to_vec(),
        };
        let mut deliveries = self
            .authority_deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A new session never reuses another session's cached authority.
        let prefix = format!("{session_id}|");
        deliveries.retain(|existing, _| existing.starts_with(&prefix));
        deliveries.insert(key.to_owned(), cached);
        Ok(())
    }

    /// Fetch the signed authority for one handshake, sharing the per
    /// `(session, host)` single-flight with concurrent callers.
    pub(super) async fn authority_for_handshake_with<F, Fut>(
        &self,
        session_id: &str,
        host_id: &str,
        fetch: F,
    ) -> CoreResult<(Vec<u8>, AuthorityWindow)>
    where
        F: FnOnce(i64) -> Fut,
        Fut: std::future::Future<Output = CoreResult<(Vec<u8>, AuthorityWindow)>>,
    {
        let key = format!("{session_id}|{host_id}");
        let now = crate::util::now_unix_ms();
        if let Some(cached) = self.reusable_authority(&key, now) {
            self.diagnostics
                .record_resume_timing("authority_ready", "cached", Some(true));
            return Ok(cached);
        }
        let delivery_lock = self.authority_delivery_lock(&key, session_id);
        let _guard = delivery_lock.lock().await;
        let now = crate::util::now_unix_ms();
        if let Some(cached) = self.reusable_authority(&key, now) {
            return Ok(cached);
        }
        let (raw, window) = fetch(now).await?;
        // Malformed/expired windows keep their established error classes
        // (`ProtocolIncompatible` / `AuthenticationRequired`) before the
        // headroom rule below can mask them.
        Self::validate_authority_window(window, now)?;
        // The freshly fetched permit is subject to the same headroom rule as a
        // reused one: the Host re-checks `expires > now` when it verifies
        // message 3, so a short or clock-skewed permit would otherwise be
        // staged by message 1 and rejected after message 2 as a terminal
        // `Unauthorized`. Fail closed and retryable before anything is sent.
        let remaining = window.expires_at_unix_ms.saturating_sub(now);
        if remaining <= Self::authority_handshake_headroom() {
            return Err(CoreError::Unavailable(format!(
                "Host authority expires in {remaining}ms, before the channel handshake can finish"
            )));
        }
        self.store_authority(&key, session_id, &raw, window, now)?;
        self.diagnostics
            .record_resume_timing("authority_ready", "handshake", None);
        Ok((raw, window))
    }

    /// Signed validity a permit needs before a *new* handshake may start it.
    ///
    /// The Host verifies message 3 against `expires > now`, and the whole
    /// handshake budget is [`crate::runtime::channel::HANDSHAKE_TIMEOUT_MS`], so
    /// a permit with less than that plus the expiry margin left could expire
    /// mid-handshake even though it is still valid at message 1.
    fn authority_handshake_headroom() -> i64 {
        crate::runtime::channel::HANDSHAKE_TIMEOUT_MS + AUTHORITY_EXPIRY_MARGIN_MS
    }

    /// Fetch the Cloud-signed scoped authority for this Host **without** any
    /// Access relay, for carriage in SIGMA-I message 1.
    ///
    /// The raw `ScopedAuthority` bytes are exactly what Central signed; the Host
    /// verifies them and stages the permit atomically with the handshake. Only
    /// managed Cloud sessions carry one; a standalone device token returns
    /// `Ok(None)` and the handshake sends an empty `scoped_authority`.
    pub(super) async fn fetch_authority_for_handshake(
        &self,
        host_id: &str,
    ) -> CoreResult<Option<HandshakeAuthority>> {
        // `Ok(None)` (no authority staged, empty message-1 field) is only
        // reachable for a standalone profile: `cloud_session_id` returns
        // `AuthenticationRequired` for a Cloud-service instance with no
        // retained App session, so a cloud-managed Host can never fall back to
        // a legacy channel without an App-session proof through this path.
        // (The Hub's `proof_expected` gate remains the authoritative dispatch
        // guard for non-Core clients.)
        let Some(session_id) = self.cloud_session_id()? else {
            return Ok(None);
        };
        // Resolve the proof key first: it is the single source of truth for
        // "this is a managed session we can prove". If the Access client fell
        // back to a device token (or the retained key belongs to a superseded
        // session) the handshake must fail now, before message 1 leaves a
        // pending handshake on the Host, never after message 2.
        let access = self.access_client().await?;
        let proof_key = access
            .session_proof_key()?
            .ok_or(CoreError::AuthenticationRequired)?;
        let expected_proof_public_key = proof_key.public_key()?;
        let session = session_id.clone();
        let (raw, window) = self
            .authority_for_handshake_with(&session_id, host_id, move |now| async move {
                self.fetch_signed_authority(&session, host_id, now, &expected_proof_public_key)
                    .await
            })
            .await?;
        self.diagnostics
            .record_stage("core", "authority", "staged", "none");
        Ok(Some(HandshakeAuthority {
            raw,
            window,
            proof_key,
        }))
    }

    /// Fetch and validate one signed authority from Central. The window comes
    /// from the signed message, never from local time.
    async fn fetch_signed_authority(
        &self,
        session_id: &str,
        host_id: &str,
        now: i64,
        expected_proof_public_key: &[u8],
    ) -> CoreResult<(Vec<u8>, AuthorityWindow)> {
        let config = self.require_config()?;
        let account = self.account_client(false).await?;
        let raw = account
            .authority_for_host(host_id, &config.device_id)
            .await?;
        let authority =
            <whalerein_proto::ScopedAuthority as prost::Message>::decode(raw.as_slice())
                .map_err(|_| CoreError::ProtocolIncompatible)?;
        if authority.session_id != session_id
            || authority.host_id != host_id
            || authority.device_id != config.device_id
        {
            return Err(CoreError::AuthenticationRequired);
        }
        // The App-session proof key is immutable for the session: the Host
        // stages it with the authority and verifies every later proof against
        // it. A minted authority (handshake or renewal) that names another key
        // could never be proven by this client, so reject it locally before it
        // is staged in message 1 or relayed to the Host.
        if authority.session_proof_public_key.as_slice() != expected_proof_public_key {
            return Err(CoreError::AuthenticationRequired);
        }
        let window = AuthorityWindow {
            issued_at_unix_ms: authority.issued_at_unix_ms,
            expires_at_unix_ms: authority.expires_at_unix_ms,
        };
        Self::validate_authority_window(window, now)?;
        Ok((raw, window))
    }

    /// Fetch a fresh authority from Central and relay it through Access so the
    /// Host refreshes the permit it staged for an already-installed channel.
    ///
    /// This is the renewal path only: a new channel carries the authority in
    /// message 1 and never relays. The Access relay (`POST
    /// /v1/hosts/{id}/authority`) remains the in-channel renewal mechanism the
    /// Host keeps for a live channel that cannot re-handshake on every
    /// `proof_expected` dispatch.
    pub(super) async fn renew_authority_for_host(&self, host_id: &str) -> CoreResult<()> {
        let Some(session_id) = self.cloud_session_id()? else {
            return Ok(());
        };
        let key = format!("{session_id}|{host_id}");
        // INVARIANT: this per-`(session, host)` delivery lock is what makes the
        // Host's `issued_at` supersede rule safe. It is held across the whole
        // mint *and* relay, so two renewals can never mint overlapping windows
        // whose arrival order at the Host is reversed (the Host rejects a
        // permit whose `issued_at` is not newer than the staged one as
        // `authority superseded`). This method is the only caller of
        // `relay_authority`; the handshake path carries the permit in message 1
        // and never relays.
        let delivery_lock = self.authority_delivery_lock(&key, &session_id);
        let _guard = delivery_lock.lock().await;
        let now = crate::util::now_unix_ms();
        if let Some(cached) = self.cached_authority(&key) {
            // Another caller (or the background task) already refreshed it: a
            // renewal is only skipped while the cached entry is before its
            // renewal instant, not merely while it is unexpired.
            if now < cached.renew_after {
                return Ok(());
            }
        }
        // A renewal must preserve the App-session proof key the Host staged:
        // resolve the key the client can actually prove with before accepting
        // or relaying a Central mint.
        let access = self.access_client().await?;
        let proof_key = access
            .session_proof_key()?
            .ok_or(CoreError::AuthenticationRequired)?;
        let expected_proof_public_key = proof_key.public_key()?;
        let (raw, window) = self
            .fetch_signed_authority(&session_id, host_id, now, &expected_proof_public_key)
            .await?;
        // INVARIANT: the relay is issued under the delivery lock acquired
        // above, and the cache is updated before that guard is dropped, so the
        // Host observes renewals in mint order and never sees a superseded
        // permit for this scope.
        access.relay_authority(host_id, &raw).await?;
        self.diagnostics
            .record_stage("core", "authority", "renewed", "none");
        self.store_authority(&key, &session_id, &raw, window, now)?;
        Ok(())
    }

    /// Begin the per `(session, host)` single-flight gate for one background
    /// renewal. `None` means a renewal for the same Host is already running.
    fn begin_authority_renewal(&self, key: &str) -> Option<AuthorityRenewalGuard> {
        let mut renewals = self
            .authority_renewals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !renewals.insert(key.to_owned()) {
            return None;
        }
        Some(AuthorityRenewalGuard {
            renewals: self.authority_renewals.clone(),
            key: key.to_owned(),
        })
    }

    /// Spawn one non-blocking, single-flight authority renewal.
    ///
    /// A synchronous/FFI caller may drive `Core` outside a Tokio runtime;
    /// `tokio::spawn` would panic there, so the background path is skipped and
    /// the blocking renewal decision remains the safety net.
    fn spawn_background_authority_renewal(&self, host_id: &str, key: String) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let Some(guard) = self.begin_authority_renewal(&key) else {
            return;
        };
        #[cfg(test)]
        self.authority_renewal_spawns
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let core = self.clone();
        let host_id = host_id.to_owned();
        tokio::spawn(async move {
            let _guard = guard;
            // Background renewal failure must never fail the caller's reuse;
            // the next renewal decision retries while the permit is valid.
            let _ = core.renew_authority_for_host(&host_id).await;
        });
    }

    /// Keep the authority staged on a reused channel fresh.
    ///
    /// A channel is reused without a handshake, so this is the only place that
    /// can notice the 60s permit decaying under it. Past 70% of the signed
    /// lifetime the renewal runs in the background (the caller is never
    /// blocked); only an expired or nearly expired permit is renewed inline,
    /// because the next `proof_expected` dispatch would otherwise be refused.
    async fn maintain_authority_for_reuse(&self, host_id: &str) -> CoreResult<()> {
        let Some(session_id) = self.cloud_session_id()? else {
            return Ok(());
        };
        let key = format!("{session_id}|{host_id}");
        let now = crate::util::now_unix_ms();
        let Some(cached) = self.cached_authority(&key) else {
            // No permit is tracked for this channel: refresh it in the
            // background so later `proof_expected` dispatches stay authorized.
            self.spawn_background_authority_renewal(host_id, key);
            return Ok(());
        };
        match Self::authority_renewal_decision(cached.window(), now) {
            AuthorityRenewal::None => {
                self.diagnostics
                    .record_resume_timing("authority_ready", "cached", Some(true));
                Ok(())
            }
            AuthorityRenewal::Background => {
                self.spawn_background_authority_renewal(host_id, key);
                self.diagnostics
                    .record_resume_timing("authority_ready", "background", Some(true));
                Ok(())
            }
            AuthorityRenewal::Blocking => {
                self.renew_authority_for_host(host_id).await?;
                self.diagnostics
                    .record_resume_timing("authority_ready", "renewed", Some(true));
                Ok(())
            }
        }
    }

    /// Drop every cached signed authority and any in-flight renewal marker.
    ///
    /// Called on identity reset and key rotation so a forgotten or replaced
    /// profile cannot leave Cloud-issued permits (or the sessions that name
    /// them) resident in memory. Sign-out and Host revocation clear the same
    /// state on their own paths.
    pub(super) fn clear_authority_state(&self) {
        self.authority_deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.authority_renewals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    /// Drop the staged authority for one Host after the Hub lost its channel
    /// registry. Other Hosts and other App sessions keep their permits.
    pub(super) fn clear_authority_for_host(&self, host_id: &str) {
        let suffix = format!("|{host_id}");
        self.authority_deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|key, _| !key.ends_with(&suffix));
    }

    /// Install a synthetic cached authority so a test can place the renewal
    /// decision at an exact point of its signed lifetime without waiting.
    #[cfg(test)]
    pub(super) fn cache_authority_for_test(
        &self,
        session_id: &str,
        host_id: &str,
        issued_at_unix_ms: i64,
        expires_at_unix_ms: i64,
        raw: Vec<u8>,
    ) -> CoreResult<()> {
        let key = format!("{session_id}|{host_id}");
        self.store_authority(
            &key,
            session_id,
            &raw,
            AuthorityWindow {
                issued_at_unix_ms,
                expires_at_unix_ms,
            },
            crate::util::now_unix_ms(),
        )
    }

    pub(crate) async fn ensure_channel(
        &self,
        host_id: &str,
        force_new: bool,
    ) -> CoreResult<crate::security::SecureChannel> {
        Ok(self
            .ensure_channel_inner(host_id, force_new, None)
            .await?
            .channel)
    }

    async fn ensure_channel_after(
        &self,
        host_id: &str,
        stale_channel_id: &str,
    ) -> CoreResult<crate::security::SecureChannel> {
        Ok(self
            .ensure_channel_inner(host_id, true, Some(stale_channel_id))
            .await?
            .channel)
    }

    pub(super) async fn ensure_channel_inner(
        &self,
        host_id: &str,
        force_new: bool,
        stale_channel_id: Option<&str>,
    ) -> CoreResult<EnsuredChannel<()>> {
        self.ensure_channel_for(host_id, force_new, stale_channel_id, |_| ())
            .await
    }

    /// Ensure a channel while letting the caller attach to the transport it
    /// settled on.
    ///
    /// The prepared value is produced synchronously as soon as the connection
    /// exists (before admission), and again for every replacement the managed
    /// authorization retry opens, so an observation never misses a frame. It is
    /// absent only on the test-only legacy HTTP query lane, which has no
    /// transport to attach to.
    pub(crate) async fn ensure_channel_for<T>(
        &self,
        host_id: &str,
        force_new: bool,
        stale_channel_id: Option<&str>,
        prepare: impl Fn(&std::sync::Arc<crate::connection::HostConnection>) -> T,
    ) -> CoreResult<EnsuredChannel<T>> {
        #[cfg(test)]
        let legacy_http = self
            .legacy_http_queries
            .load(std::sync::atomic::Ordering::Relaxed);
        #[cfg(not(test))]
        let legacy_http = false;
        if !force_new && stale_channel_id.is_none() && !self.runtime.is_revoked() {
            if let Some(channel) = self
                .runtime
                .channel(host_id)
                .filter(|channel| !channel.rotation_required())
            {
                if legacy_http {
                    return Ok(EnsuredChannel {
                        connection: None,
                        prepared: None,
                        channel,
                    });
                }
                // A cached channel survives a client WebSocket reconnect: the
                // channel is Client<->Hub end-to-end state that the Hub keeps
                // for 30 minutes, while the Access socket is only a carrier.
                // Wait for the carrier and keep the staged authority fresh
                // concurrently, so a cold authority renewal and the WebSocket
                // dial cost `max` instead of their sum.
                let regional = self.cloud_transport().await?;
                let ws_reused = self.connections.running(host_id).is_some_and(|conn| {
                    conn.snapshot().state == crate::api::ConnectionState::Connected
                });
                let cancellation = Cancellation::new();
                let (ready, authority) = tokio::join!(
                    self.ready_host_transport(host_id, regional, &cancellation, &prepare),
                    self.maintain_authority_for_reuse(host_id),
                );
                let (connection, prepared) = ready.inspect_err(|error| {
                    self.diagnostics.record_stage(
                        error.source_layer(),
                        "ws_subscription",
                        "unavailable",
                        error.code(),
                    );
                })?;
                self.diagnostics.record_resume_timing(
                    "ws_connected",
                    self.diagnostics.ws_family(),
                    Some(ws_reused),
                );
                authority?;
                // A revocation or a Hub-offline presence that landed while the
                // carrier was recovering may have cleared the channel. If the
                // device is still authorized, fall through to negotiate a fresh
                // channel immediately instead of failing the caller with a
                // retryable error and incurring backoff.
                if let Some(channel) = self
                    .runtime
                    .channel(host_id)
                    .filter(|channel| !channel.rotation_required())
                {
                    self.diagnostics
                        .record_resume_timing("channel_ready", "reused", Some(true));
                    return Ok(EnsuredChannel {
                        connection: Some(connection),
                        prepared: Some(prepared),
                        channel,
                    });
                }
                if self.runtime.is_revoked() {
                    return Err(CoreError::Revoked);
                }
                drop(prepared);
            }
        }
        self.diagnostics
            .record_stage("core", "handshake", "started", "none");
        #[cfg(test)]
        if legacy_http {
            let config = self.require_config()?;
            let identity = self.device_identity()?;
            let access = self.access_client().await?;
            let expected = self.confirmed_host_fingerprint(host_id)?;
            let grant_id = self.confirmed_host_grant_id(host_id);
            let channel = crate::runtime::channel::ensure_channel(
                &self.runtime,
                &access,
                &identity.key,
                host_id,
                &config.device_id,
                force_new,
                Some(&expected),
                grant_id.as_deref(),
            )
            .await?;
            return Ok(EnsuredChannel {
                connection: None,
                prepared: None,
                channel,
            });
        }
        let handshake = async {
            let config = self.require_config()?;
            let identity = self.device_identity()?;
            let access = self.access_client().await?;
            let expected = self.confirmed_host_fingerprint(host_id)?;
            // The grant identity is read once at handshake start and travels
            // inside the authenticated Noise hello; the Host checks it against
            // its own active snapshot. A legacy profile sends nothing.
            let grant_id = config.host_grant_id_for(host_id).map(str::to_owned);
            let regional = self.cloud_transport().await?;
            let ws_reused = self.connections.running(host_id).is_some_and(|conn| {
                conn.snapshot().state == crate::api::ConnectionState::Connected
            });
            // The Cloud-signed authority and the authorized WebSocket
            // subscription are independent, so a cold connect pays for
            // `max(authority, ws_ready)` instead of their sum. `join!` is used
            // deliberately instead of `try_join!`: dropping the losing branch
            // would cancel a partially-started shared Host connection, so both
            // futures are allowed to settle and the error precedence is applied
            // explicitly afterwards. That precedence is the serial order this
            // replaced (authority first, then transport readiness), so a caller
            // observes the same `CoreError` a serial run would have produced.
            let cancellation = Cancellation::new();
            let (authority, ready) = tokio::join!(
                self.fetch_authority_for_handshake(host_id),
                self.ready_host_transport(host_id, regional, &cancellation, &prepare),
            );
            let authority = authority?;
            let (connection, prepared) = ready.inspect_err(|error| {
                self.diagnostics.record_stage(
                    error.source_layer(),
                    "ws_subscription",
                    "unavailable",
                    error.code(),
                );
            })?;
            self.diagnostics.record_resume_timing(
                "ws_connected",
                self.diagnostics.ws_family(),
                Some(ws_reused),
            );
            let signed_authority =
                authority
                    .as_ref()
                    .map(|authority| crate::runtime::channel::ChannelAuthority {
                        raw: authority.raw.as_slice(),
                        issued_at_unix_ms: authority.window.issued_at_unix_ms,
                        expires_at_unix_ms: authority.window.expires_at_unix_ms,
                        proof_key: &authority.proof_key,
                    });
            let opened = if let Some(stale) = stale_channel_id {
                ensure_channel_after_on(
                    &self.runtime,
                    &access,
                    &identity.key,
                    &connection,
                    host_id,
                    &config.device_id,
                    stale,
                    Some(&expected),
                    grant_id.as_deref(),
                    signed_authority,
                )
                .await
            } else {
                ensure_channel_on(
                    &self.runtime,
                    &access,
                    &identity.key,
                    &connection,
                    host_id,
                    &config.device_id,
                    force_new,
                    Some(&expected),
                    grant_id.as_deref(),
                    signed_authority,
                )
                .await
            };
            opened.map(|channel| (connection, prepared, channel))
        };
        let opened = match tokio::time::timeout(
            Duration::from_millis(crate::runtime::channel::HANDSHAKE_TIMEOUT_MS as u64),
            handshake,
        )
        .await
        {
            Err(_) | Ok(Err(CoreError::Timeout)) => Err(CoreError::Unavailable(
                "Host channel establishment timed out".into(),
            )),
            Ok(result) => result,
        };
        self.diagnostics.record_stage(
            opened
                .as_ref()
                .err()
                .map_or("core", CoreError::source_layer),
            "handshake",
            if opened.is_ok() {
                "succeeded"
            } else {
                "failed"
            },
            opened.as_ref().err().map_or("none", CoreError::code),
        );
        let (connection, prepared, channel) = self.settle(opened).await?;
        self.diagnostics
            .record_resume_timing("channel_ready", "handshake", Some(false));
        Ok(EnsuredChannel {
            connection: Some(connection),
            prepared: Some(prepared),
            channel,
        })
    }

    pub(crate) async fn query(
        &self,
        host_id: &str,
        payload: RequestPayload,
    ) -> CoreResult<ResponsePayload> {
        let payload_label = Self::request_payload_name(&payload);
        let expected_session = self.cloud_session_id()?;
        let result = async {
            self.ensure_authorized_host(host_id)?;
            require_classified_payload(&payload)?;
            let config = self.require_config()?;
            let channel = self.ensure_channel(host_id, false).await?;
            require_payload_capability(&self.runtime, host_id, &payload, &self.diagnostics)?;
            let commands = self
                .command_service_for_session(expected_session.as_deref())
                .await?
                .with_outbound_envelope(self.outbound_envelope_bytes(host_id));
            match commands
                .query(host_id, &config.device_id, &channel, payload.clone())
                .await
            {
                Err(error)
                    if matches!(error, CoreError::ChannelMismatch)
                        || error.host_channel_replaced()
                        || error.device_authorization_lost() =>
                {
                    // A host reconnect discards its channels. Read-only queries
                    // may negotiate once more; control commands are never resent.
                    self.diagnostics.record_stage(
                        error.source_layer(),
                        "query_channel_recovery",
                        "retrying",
                        error.code(),
                    );
                    let fresh = self
                        .ensure_channel_after(host_id, channel.channel_id())
                        .await?;
                    require_payload_capability(
                        &self.runtime,
                        host_id,
                        &payload,
                        &self.diagnostics,
                    )?;
                    commands
                        .query(host_id, &config.device_id, &fresh, payload)
                        .await
                }
                other => other,
            }
        }
        .await;
        self.diagnostics.record_query(
            result
                .as_ref()
                .err()
                .map_or("core", CoreError::source_layer),
            "query",
            if result.is_ok() {
                "succeeded"
            } else {
                "failed"
            },
            result.as_ref().err().map_or("none", CoreError::code),
            payload_label,
        );
        self.settle(result).await
    }

    /// Fixed, content-free name for a query payload. A failed query must be
    /// attributable to its purpose; the transport layer only sees encrypted
    /// bodies and cannot answer that.
    pub(super) fn request_payload_name(payload: &RequestPayload) -> &'static str {
        match payload.payload {
            Some(whalerein_proto::request_payload::Payload::ListSessions(_)) => "list_sessions",
            Some(whalerein_proto::request_payload::Payload::ListSources(_)) => "list_sources",
            Some(whalerein_proto::request_payload::Payload::GetRuntimeSnapshot(_)) => {
                "get_runtime_snapshot"
            }
            Some(whalerein_proto::request_payload::Payload::GetSession(_)) => "get_session",
            Some(whalerein_proto::request_payload::Payload::GetApproval(_)) => "get_approval",
            Some(whalerein_proto::request_payload::Payload::GetCommandResult(_)) => {
                "get_command_result"
            }
            Some(whalerein_proto::request_payload::Payload::SendMessage(_)) => "send_message",
            Some(whalerein_proto::request_payload::Payload::Interrupt(_)) => "interrupt",
            Some(whalerein_proto::request_payload::Payload::ResolveApproval(_)) => {
                "resolve_approval"
            }
            Some(whalerein_proto::request_payload::Payload::Ping(_)) => "ping",
            Some(whalerein_proto::request_payload::Payload::ListApprovals(_)) => "list_approvals",
            Some(whalerein_proto::request_payload::Payload::ReadHistory(_)) => "read_history",
            Some(whalerein_proto::request_payload::Payload::WatchSession(_)) => "watch_session",
            Some(whalerein_proto::request_payload::Payload::CheckVersions(_)) => "check_versions",
            Some(whalerein_proto::request_payload::Payload::UnwatchSession(_)) => "unwatch_session",
            Some(whalerein_proto::request_payload::Payload::ReadMessageReply(_)) => {
                "read_message_reply"
            }
            Some(whalerein_proto::request_payload::Payload::GetHostCapabilities(_)) => {
                "get_host_capabilities"
            }
            Some(whalerein_proto::request_payload::Payload::ListDirectory(_)) => "list_directory",
            Some(whalerein_proto::request_payload::Payload::SearchWorkspaceFiles(_)) => {
                "search_workspace_files"
            }
            Some(whalerein_proto::request_payload::Payload::CreateDirectory(_)) => {
                "create_directory"
            }
            Some(whalerein_proto::request_payload::Payload::ListComposerCommands(_)) => {
                "list_composer_commands"
            }
            Some(whalerein_proto::request_payload::Payload::ListModels(_)) => "list_models",
            Some(whalerein_proto::request_payload::Payload::ReadSessionModel(_)) => {
                "read_session_model"
            }
            Some(whalerein_proto::request_payload::Payload::SelectSessionModel(_)) => {
                "select_session_model"
            }
            Some(whalerein_proto::request_payload::Payload::WaitSession(_)) => "wait_session",
            Some(whalerein_proto::request_payload::Payload::CancelSessionWait(_)) => {
                "cancel_session_wait"
            }
            Some(whalerein_proto::request_payload::Payload::ReadWaitState(_)) => "read_wait_state",
            Some(whalerein_proto::request_payload::Payload::CreateSession(_)) => "create_session",
            Some(whalerein_proto::request_payload::Payload::ReadPendingQueue(_)) => {
                "read_pending_queue"
            }
            Some(whalerein_proto::request_payload::Payload::UpdatePendingQueue(_)) => {
                "update_pending_queue"
            }
            Some(whalerein_proto::request_payload::Payload::ListQuestions(_)) => "list_questions",
            Some(whalerein_proto::request_payload::Payload::GetQuestion(_)) => "get_question",
            Some(whalerein_proto::request_payload::Payload::AnswerQuestion(_)) => "answer_question",
            Some(whalerein_proto::request_payload::Payload::CancelQuestion(_)) => "cancel_question",
            Some(whalerein_proto::request_payload::Payload::CancelQuestionAnswer(_)) => {
                "cancel_question_answer"
            }
            Some(whalerein_proto::request_payload::Payload::ForkSession(_)) => "fork_session",
            Some(whalerein_proto::request_payload::Payload::OpenAttachment(_)) => "open_attachment",
            None => "unspecified",
        }
    }

    pub(super) async fn control(
        &self,
        host_id: &str,
        payload: RequestPayload,
    ) -> CoreResult<CommandHandle> {
        self.control_with_id(host_id, payload, None).await
    }

    async fn control_with_id(
        &self,
        host_id: &str,
        payload: RequestPayload,
        command_id: Option<&str>,
    ) -> CoreResult<CommandHandle> {
        self.control_with_identity(host_id, payload, command_id, None)
            .await
    }

    pub(super) async fn control_with_identity(
        &self,
        host_id: &str,
        payload: RequestPayload,
        command_id: Option<&str>,
        request_id: Option<&str>,
    ) -> CoreResult<CommandHandle> {
        let expected_session = self.cloud_session_id()?;
        let submitted_ns = self.diagnostics.bench().now_ns();
        let result = async {
            require_classified_payload(&payload)?;
            let config = self.require_config()?;
            let channel = self.ensure_channel(host_id, false).await?;
            require_payload_capability(&self.runtime, host_id, &payload, &self.diagnostics)?;
            let commands = self
                .command_service_for_session(expected_session.as_deref())
                .await?
                .with_outbound_envelope(self.outbound_envelope_bytes(host_id))
                .with_host_fingerprint(Some(self.confirmed_host_fingerprint(host_id)?));
            let submitted = match (command_id, request_id) {
                (None, None) => {
                    commands
                        .control(host_id, &config.device_id, &channel, payload)
                        .await
                }
                (Some(id), None) => {
                    commands
                        .control_with_id(host_id, &config.device_id, &channel, payload, Some(id))
                        .await
                }
                (id, request_id) => {
                    commands
                        .control_with_identity(
                            host_id,
                            &config.device_id,
                            &channel,
                            payload,
                            id,
                            request_id,
                        )
                        .await
                }
            };
            match submitted {
                Ok(handle) => Ok(handle),
                Err(CoreError::StaleCommand {
                    request_id,
                    command_id,
                }) => {
                    self.recover_command(host_id, &request_id, &command_id)
                        .await
                }
                Err(error) => Err(error),
            }
        }
        .await;
        // A failed submission has no canonical request identity exposed here;
        // the receipt/dequeue path reports the failure. Do not invent a token.
        if let Ok(handle) = &result {
            // Admission and the authoritative receipt share the canonical
            // request identity. The admission stamp uses the boundary reading
            // captured before submission.
            self.emit_command(
                &handle.request_id,
                1,
                CommandStage::Admit,
                None,
                None,
                Some(submitted_ns),
            );
            self.emit_command(
                &handle.request_id,
                1,
                CommandStage::Receipt,
                None,
                None,
                None,
            );
        }
        self.settle(result).await
    }

    /// Emit one command-boundary fact under the canonical request token.
    fn emit_command(
        &self,
        request_id: &str,
        attempt: u64,
        stage: CommandStage,
        outcome: Option<CommandOutcome>,
        reason: Option<String>,
        ts: Option<u64>,
    ) {
        let bench = self.diagnostics.bench();
        if !bench.enabled() {
            return;
        }
        let event = BenchEvent::CoreCommand {
            request: bench.token(TokenDomain::Request, request_id),
            attempt,
            stage,
            outcome,
            reason,
        };
        match ts {
            Some(ts) => bench.emit_at(event, ts),
            None => bench.emit(event),
        }
    }

    /// List durable unfinished control identities. Payloads and credentials are excluded.
    pub fn pending_commands(&self) -> CoreResult<Vec<PendingCommand>> {
        self.require_config()?;
        Ok(self.cache()?.pending_commands()?)
    }

    /// Recover a previously submitted control without submitting it again.
    /// This also works after cancellation or reopening the same device profile.
    pub async fn recover_pending_command(&self, request_id: &str) -> CoreResult<CommandHandle> {
        let managed = self.cloud_session_id()?.is_some();
        let config = self.require_config()?;
        let pending = match self
            .pending_commands()?
            .into_iter()
            .find(|command| command.request_id == request_id)
        {
            Some(pending) => pending,
            None => return Err(CoreError::NotFound("pending command not found".into())),
        };
        if pending.host_id.is_empty()
            || pending.device_id != config.device_id
            || (!managed && pending.access_url != config.access_url)
        {
            return Err(CoreError::Conflict(
                "command recovery identity is unavailable for this profile".into(),
            ));
        }
        if !crate::pairing::fingerprints_match(
            &pending.host_fingerprint,
            &self.confirmed_host_fingerprint(&pending.host_id)?,
        ) {
            return Err(CoreError::Conflict(
                "command belongs to a different confirmed Host identity".into(),
            ));
        }
        let access = self.access_client().await?;
        let read = match self.connections.running(&pending.host_id) {
            Some(connection) => {
                let deadline = tokio::time::Instant::now() + access.request_timeout();
                match connection.wait_request_lane(deadline).await {
                    Ok(lane) => lane.read(&pending.request_id).await,
                    Err(error) => Err(error),
                }
            }
            #[cfg(any(test, feature = "test-support"))]
            None => access.get_request(&pending.request_id).await,
            #[cfg(not(any(test, feature = "test-support")))]
            None => Err(crate::access::http::AccessError::transport(
                "the host request lane is not ready",
            )),
        };
        match read {
            Ok(state) => {
                if state.request_id != pending.request_id
                    || state.host_id != pending.host_id
                    || state.device_id != pending.device_id
                    || state.command_id != pending.command_id
                {
                    return Err(CoreError::Security(
                        "command recovery response identity mismatch".into(),
                    ));
                }
                // Access stores an opaque status copy. A contradictory negative
                // copy cannot override the authenticated Host command journal;
                // query the original command on a fresh channel below.
            }
            // No Access copy at all, or one whose request TTL has passed:
            // the durable Host journal is still authoritative for a command
            // that may have executed. Do not discard recoverable work just
            // because the control-plane row expired.
            Err(error)
                if error.status == Some(404)
                    || error.code == Some(whalerein_proto::ErrorCode::Expired) => {}
            Err(error) => return self.settle(Err(error.into())).await,
        }
        let result = self
            .recover_command(&pending.host_id, &pending.request_id, &pending.command_id)
            .await;
        self.settle(result).await
    }

    pub(super) fn uncertain_recovery_error(&self, error: CoreError) -> CoreError {
        self.diagnostics.record_stage(
            error.source_layer(),
            "command_result_recovery",
            "unavailable",
            error.code(),
        );
        match error {
            // Preserve integrity warnings and actionable terminal outcomes;
            // they do not assert the command failed. Authority closure and
            // re-auth outcomes stay terminal like Revoked so the caller can
            // re-authenticate instead of seeing an unknown command result.
            CoreError::FingerprintMismatch { .. }
            | CoreError::Security(_)
            | CoreError::Revoked
            | CoreError::RevokedRetentionUnverified
            | CoreError::AuthenticationRequired
            | CoreError::AuthorizationExpired
            | CoreError::AuthorityClosed(_) => error,
            _ => CoreError::UnknownResult,
        }
    }

    /// After a reconnect, recover the terminal command result over a new
    /// channel using the encrypted `GetCommandResult` query.
    pub(super) async fn recover_command(
        &self,
        host_id: &str,
        request_id: &str,
        command_id: &str,
    ) -> CoreResult<CommandHandle> {
        let expected_session = self.cloud_session_id()?;
        self.diagnostics
            .record_stage("host", "command_result_recovery", "started", "none");
        let config = self.require_config()?;
        let mut channel = self
            .ensure_channel(host_id, true)
            .await
            .map_err(|error| self.uncertain_recovery_error(error))?;
        let commands = self
            .command_service_for_session(expected_session.as_deref())
            .await?;
        for attempt in 0..10u32 {
            match commands
                .get_command_result(host_id, &config.device_id, &channel, command_id)
                .await
            {
                Ok(result) => {
                    self.emit_command(
                        request_id,
                        attempt as u64 + 1,
                        CommandStage::Recover,
                        Some(CommandOutcome::Ok),
                        None,
                        None,
                    );
                    return commands.handle_from_command_result(request_id, command_id, &result);
                }
                Err(CoreError::UnknownResult) if attempt < 9 => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(error)
                    if attempt < 9
                        && (matches!(error, CoreError::ChannelMismatch)
                            || error.device_authorization_lost()) =>
                {
                    channel = self
                        .ensure_channel_after(host_id, channel.channel_id())
                        .await
                        .map_err(|error| self.uncertain_recovery_error(error))?;
                }
                Err(error) => {
                    self.emit_command(
                        request_id,
                        attempt as u64 + 1,
                        CommandStage::Recover,
                        Some(if matches!(error, CoreError::Timeout) {
                            CommandOutcome::Timeout
                        } else {
                            CommandOutcome::Error
                        }),
                        Some(error.code().to_owned()),
                        None,
                    );
                    return Err(self.uncertain_recovery_error(error));
                }
            }
        }
        self.emit_command(
            request_id,
            10,
            CommandStage::Recover,
            Some(CommandOutcome::Timeout),
            None,
            None,
        );
        Err(CoreError::UnknownResult)
    }

    // -----------------------------------------------------------------
    // Pairing
    // -----------------------------------------------------------------

    /// Observe the source queue without caching its contents.
    pub async fn pending_queue(&self, key: &SessionKey) -> CoreResult<PendingQueue> {
        self.authorized_session(key)?;
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let response = self
            .query(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::ReadPendingQueue(
                        whalerein_proto::ReadPendingQueue {
                            session_id: session_id.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::PendingQueue(queue))
                if queue.session_id == session_id =>
            {
                Ok(queue.into())
            }
            Some(whalerein_proto::response_payload::Payload::PendingQueue(_)) => {
                Err(CoreError::Security("pending queue scope mismatch".into()))
            }
            _ => Err(CoreError::ProtocolIncompatible),
        }
    }

    /// Apply one source-owned queued item action. A separate read refreshes the view.
    pub async fn update_pending_queue(
        &self,
        key: &SessionKey,
        item_id: &str,
        action: PendingQueueAction,
        text: &str,
    ) -> CoreResult<CommandHandle> {
        self.authorized_session(key)?;
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let handle = self
            .control(
                host,
                RequestPayload {
                    payload: Some(
                        whalerein_proto::request_payload::Payload::UpdatePendingQueue(
                            whalerein_proto::UpdatePendingQueue {
                                session_id: session_id.to_owned(),
                                item_id: item_id.to_owned(),
                                action: whalerein_proto::QueueAction::from(action) as i32,
                                text: text.to_owned(),
                            },
                        ),
                    ),
                },
            )
            .await?;
        if !matches!(
            handle.status,
            OnlineStatus::HostAccepted | OnlineStatus::Received
        ) {
            return Ok(handle);
        }
        self.await_command_terminal(host, handle).await
    }

    #[cfg(test)]
    pub async fn send_message(&self, key: &SessionKey, text: &str) -> CoreResult<CommandHandle> {
        self.send_message_with_delivery(key, text, DeliveryMode::EnqueueAfterRun)
            .await
    }

    #[cfg(test)]
    pub async fn send_message_with_delivery(
        &self,
        key: &SessionKey,
        text: &str,
        mode: DeliveryMode,
    ) -> CoreResult<CommandHandle> {
        self.authorized_session(key)?;
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        // A non-default delivery mode is a source capability. Reject one the
        // Host does not advertise before any command is submitted; an empty
        // advertisement is a legacy Host and keeps the old pass-through path.
        if matches!(mode, DeliveryMode::StartIfIdle | DeliveryMode::Steer) {
            // Read the Source's current advertisement rather than the cached
            // session summary, which may predate this Host build.
            let list = self.sessions(host).await?;
            if let Some(capabilities) = list
                .sessions
                .iter()
                .find(|session| session.session_id == session_id)
                .and_then(|session| session.source_capabilities.as_ref())
            {
                if !capabilities.delivery_modes.is_empty()
                    && !capabilities
                        .delivery_modes
                        .iter()
                        .any(|advertised| advertised == mode.as_str_name())
                {
                    return Err(CoreError::Unsupported);
                }
            }
        }
        let cache = self.cache()?;
        let digest = cache.send_intent_digest(text);
        // A blind resend after an unknown observation is recovered instead of
        // being submitted as a second user message. Once a send resolves, the
        // intent is removed and identical text is a new message again.
        if let Some(retained) = cache.unresolved_send_intent(host, session_id, &digest)? {
            match self.recover_pending_command(&retained).await {
                Ok(handle) => {
                    if handle.status == OnlineStatus::HostAccepted
                        || handle.status == OnlineStatus::Received
                    {
                        let request_id = handle.request_id.clone();
                        let command_id = handle.command_id.clone();
                        return self
                            .observe_send_terminal(
                                host, session_id, &digest, request_id, command_id, handle,
                            )
                            .await;
                    }
                    cache.resolve_send_intent(host, session_id, &digest)?;
                    return Ok(handle);
                }
                Err(CoreError::NotFound(_)) => {
                    // The original command is gone; a fresh send cannot
                    // duplicate a message the Host no longer has.
                    cache.resolve_send_intent(host, session_id, &digest)?;
                }
                Err(error) => return Err(error),
            }
        }
        let handle = self
            .control(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::SendMessage(
                        SendMessage {
                            session_id: session_id.to_owned(),
                            text: text.to_owned(),
                            delivery_mode: whalerein_proto::DeliveryMode::from(mode) as i32,
                            images: Vec::new(),
                            remote_refs: Vec::new(),
                            uploaded_files: Vec::new(),
                            inline_files: Vec::new(),
                        },
                    )),
                },
            )
            .await?;
        if handle.status != OnlineStatus::HostAccepted {
            cache.resolve_send_intent(host, session_id, &digest)?;
            return Ok(handle);
        }
        let request_id = handle.request_id.clone();
        let command_id = handle.command_id.clone();
        self.observe_send_terminal(host, session_id, &digest, request_id, command_id, handle)
            .await
    }

    /// Follow an accepted send to a terminal receipt. An unknown observation
    /// keeps the command identity (and an idempotency record) instead of
    /// inviting a resend that would duplicate the user message.
    #[cfg(test)]
    async fn observe_send_terminal(
        &self,
        host_id: &str,
        session_id: &str,
        digest: &str,
        request_id: String,
        command_id: String,
        handle: CommandHandle,
    ) -> CoreResult<CommandHandle> {
        let result = self.await_command_terminal(host_id, handle).await;
        let cache = self.cache()?;
        match result {
            Ok(handle) => {
                cache.resolve_send_intent(host_id, session_id, digest)?;
                Ok(handle)
            }
            Err(CoreError::Timeout) => {
                // The accepted command may still deliver. Report unknown and
                // retain its identity so the retry recovers it.
                let _ =
                    cache.record_send_intent(host_id, session_id, digest, &request_id, &command_id);
                Err(CoreError::UnknownResult)
            }
            Err(CoreError::UnknownResult) => {
                let _ =
                    cache.record_send_intent(host_id, session_id, digest, &request_id, &command_id);
                Err(CoreError::UnknownResult)
            }
            Err(error) => {
                // A definitive rejection cannot create a message.
                let _ = cache.resolve_send_intent(host_id, session_id, digest);
                Err(error)
            }
        }
    }

    /// Convert `host_accepted` into a confirmed terminal result by asking the
    /// host for the command result over the current channel.
    pub(super) async fn await_command_terminal(
        &self,
        host_id: &str,
        handle: CommandHandle,
    ) -> CoreResult<CommandHandle> {
        let request_id = handle.request_id.clone();
        let terminal_ns = self.diagnostics.bench().now_ns();
        let expected_session = self.cloud_session_id()?;
        let config = self.require_config()?;
        let channel = self
            .ensure_channel(host_id, false)
            .await
            .map_err(|error| self.uncertain_recovery_error(error))?;
        let commands = self
            .command_service_for_session(expected_session.as_deref())
            .await?;
        // Renewal of the original request R lives in commands, together with
        // the result polling it protects.
        let result = commands
            .await_command_result(
                host_id,
                &config.device_id,
                &channel,
                &handle.request_id,
                &handle.command_id,
            )
            .await;
        let result = match result {
            Err(error)
                if matches!(error, CoreError::ChannelMismatch)
                    || error.device_authorization_lost() =>
            {
                self.recover_command(host_id, &handle.request_id, &handle.command_id)
                    .await
            }
            other => other,
        };
        match &result {
            Ok(_) => self.emit_command(
                &request_id,
                1,
                CommandStage::Terminal,
                Some(CommandOutcome::Ok),
                None,
                Some(terminal_ns),
            ),
            Err(error) => self.emit_command(
                &request_id,
                1,
                CommandStage::Terminal,
                Some(if matches!(error, CoreError::Timeout) {
                    CommandOutcome::Timeout
                } else if matches!(error, CoreError::UnknownResult) {
                    CommandOutcome::Late
                } else {
                    CommandOutcome::Error
                }),
                Some(error.code().to_owned()),
                Some(terminal_ns),
            ),
        }
        self.settle(result).await
    }

    /// Resolve the authorized Host that owns an approval identity.
    ///
    /// An explicit `--host` always wins; a single authorized Host is
    /// unambiguous; several authorized Hosts produce a bounded, actionable
    /// conflict instead of guessing. The approval identity is Host-scoped and
    /// is never probed across Hosts.
    #[cfg(test)]
    pub async fn approval_host(&self, explicit_host: Option<&str>) -> CoreResult<String> {
        if let Some(host) = explicit_host {
            return self.live_authorized_host(host).await;
        }
        let hosts = self.hosts().await?;
        self.approval_host_from(&hosts)
    }

    #[cfg(test)]
    fn approval_host_from(&self, hosts: &[HostInfo]) -> CoreResult<String> {
        match hosts {
            [host] => Ok(host.host_id.clone()),
            [] => Err(CoreError::NotFound("no authorized Host".into())),
            _ => Err(CoreError::Conflict(format!(
                "approval is Host-scoped and multiple Hosts are authorized ({}); specify a Host with --host",
                bounded_approval_host_candidates(hosts)
            ))),
        }
    }

    /// Read one approval's live or terminal state. The read path is the same
    /// Host-scoped identity used by approve/reject; it never guesses between
    /// several authorized Hosts.
    pub async fn get_approval(&self, host_id: &str, approval_id: &str) -> CoreResult<ApprovalInfo> {
        if approval_id.is_empty() {
            return Err(CoreError::InvalidInput("approval identity missing".into()));
        }
        self.ensure_authorized_host(host_id)?;
        let host = host_id;
        let response = self
            .query(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::GetApproval(
                        GetApproval {
                            approval_id: approval_id.to_owned(),
                        },
                    )),
                },
            )
            .await
            .map_err(|error| match error {
                CoreError::Host {
                    code: Some(whalerein_proto::ErrorCode::NotFound),
                    ..
                } => CoreError::NotFound("approval not found".into()),
                other => other,
            })?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::Approval(approval))
                if approval.approval_id == approval_id =>
            {
                Ok(ApprovalInfo::from(approval))
            }
            Some(whalerein_proto::response_payload::Payload::Approval(_)) => Err(
                CoreError::Security("approval response identity mismatch".into()),
            ),
            _ => Err(CoreError::ProtocolIncompatible),
        }
    }

    /// List the host's pending approvals, optionally scoped to one session.
    /// An explicit `--host` scope wins; otherwise the session identifies the
    /// Host (and stays ambiguous when the session exists on several Hosts).
    /// This is the read half of the approval path; approve/reject remain
    /// encrypted control commands.
    pub async fn list_approvals(
        &self,
        host_id: &str,
        session_id: &str,
    ) -> CoreResult<Vec<ApprovalInfo>> {
        self.ensure_authorized_host(host_id)?;
        let host = host_id;
        let response = self
            .query(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::ListApprovals(
                        whalerein_proto::ListApprovals {
                            session_id: session_id.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::ApprovalList(list)) => {
                if !session_id.is_empty()
                    && list
                        .approvals
                        .iter()
                        .any(|approval| approval.session_id != session_id)
                {
                    return Err(CoreError::Security("approval list scope mismatch".into()));
                }
                Ok(list.approvals.into_iter().map(ApprovalInfo::from).collect())
            }
            _ => Err(CoreError::ProtocolIncompatible),
        }
    }

    pub async fn list_questions(
        &self,
        key: &SessionKey,
        cursor: &str,
    ) -> CoreResult<QuestionPageInfo> {
        self.authorized_session(key)?;
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let response = self
            .query(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::ListQuestions(
                        whalerein_proto::ListQuestions {
                            session_id: session_id.to_owned(),
                            cursor: cursor.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::QuestionPage(page)) => {
                if page
                    .batches
                    .iter()
                    .any(|batch| batch.session_id != session_id)
                {
                    return Err(CoreError::Security(
                        "question response scope mismatch".into(),
                    ));
                }
                let encoded_bytes = prost::Message::encoded_len(&page);
                Ok(QuestionPageInfo {
                    batches: page.batches.into_iter().map(Into::into).collect(),
                    next_cursor: page.next_cursor,
                    stamp: page.stamp.map(Into::into),
                    complete: page.complete,
                    encoded_bytes,
                })
            }
            _ => Err(CoreError::ProtocolIncompatible),
        }
    }

    /// Read one authoritative question page. One-shot callers share this
    /// reader with automatic observation; neither acquires a native claim.
    pub async fn read_questions(
        &self,
        key: &SessionKey,
        cursor: &str,
    ) -> CoreResult<QuestionPageInfo> {
        self.list_questions(key, cursor).await
    }

    /// Read one authoritative question batch through the shared reader.
    pub async fn read_question(
        &self,
        key: &SessionKey,
        batch_id: &str,
    ) -> CoreResult<QuestionBatchInfo> {
        self.get_question(key, batch_id).await
    }

    pub async fn get_question(
        &self,
        key: &SessionKey,
        batch_id: &str,
    ) -> CoreResult<QuestionBatchInfo> {
        self.authorized_session(key)?;
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let response = self
            .query(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::GetQuestion(
                        whalerein_proto::GetQuestion {
                            session_id: session_id.to_owned(),
                            batch_id: batch_id.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::QuestionBatch(batch))
                if batch.session_id == session_id && batch.batch_id == batch_id =>
            {
                Ok(batch.into())
            }
            Some(whalerein_proto::response_payload::Payload::QuestionBatch(_)) => Err(
                CoreError::Security("question response scope mismatch".into()),
            ),
            _ => Err(CoreError::ProtocolIncompatible),
        }
    }

    pub async fn answer_question(
        &self,
        key: &SessionKey,
        batch: &QuestionBatchInfo,
        answers: Vec<QuestionAnswer>,
    ) -> CoreResult<CommandHandle> {
        self.answer_question_with_id(key, batch, answers, None)
            .await
    }

    /// Recover a previously submitted question answer by its stable command id
    /// without reading the question batch again or replaying the command.
    ///
    /// Returns `Ok(None)` only when the Host journal proves no command with
    /// that identity exists, so a caller with a fresh `--command-id` can fall
    /// through to the normal guarded read/validate/submit path. A found command
    /// that is still unsettled returns `UnknownResult` (never `None`), so the
    /// caller does not resubmit blindly.
    ///
    /// A recovered answer is attributed to `key.session_id` only when this
    /// profile recorded that command as an answer for the same session. The
    /// durable response carries the batch id but no session identity (Host
    /// batch ids are session-derived but opaque to Core, and a settled batch
    /// may no longer be readable), so a caller-supplied batch id cannot prove
    /// the session. A locally recorded answer for another session is refused
    /// with `Conflict`, as is a locally recorded non-answer lifecycle command
    /// even while its Host row is pending, and a Host-proven durable non-answer
    /// outcome. A pending command with neither local proof nor a Host-proven
    /// outcome, or an answer with no local session binding (for example one
    /// originated by another profile), returns `UnknownResult` instead of being
    /// attributed by batch id alone.
    pub async fn recover_answer_command(
        &self,
        key: &SessionKey,
        command_id: &str,
    ) -> CoreResult<Option<CommandHandle>> {
        self.authorized_session(key)?;
        if command_id.is_empty() {
            return Err(CoreError::InvalidInput(
                "command identity is required".into(),
            ));
        }
        let host = key.host_id.as_str();
        let config = self.require_config()?;
        let expected_session = self.cloud_session_id()?;
        let commands = self
            .command_service_for_session(expected_session.as_deref())
            .await?;
        let cache = self.cache()?;
        let local_request_id = cache.request_id_for_command(command_id)?;
        let local_identity = match &local_request_id {
            Some(request_id) => cache.command_identity(request_id)?,
            None => None,
        };
        let local_session = local_identity.as_ref().and_then(|(kind, session)| {
            (kind.is_empty() && !session.is_empty()).then_some(session.as_str())
        });
        // A command this profile recorded as a non-answer lifecycle operation
        // (create/fork) can never be recovered through the answer entry point,
        // even while its Host journal row is pending and recovery cannot yet
        // classify the durable outcome. Refuse locally before any Host I/O.
        if local_identity
            .as_ref()
            .is_some_and(|(kind, _)| !kind.is_empty())
        {
            return Err(CoreError::Conflict(
                "recovered command is not a question answer".into(),
            ));
        }
        // A command this profile recorded as an answer for a different session
        // must never be recovered through this session's key, even when the
        // caller passes a matching batch id. Refuse before any Host I/O.
        if let Some(session) = local_session {
            if session != key.session_id {
                return Err(CoreError::Conflict(
                    "recovered answer belongs to another session".into(),
                ));
            }
        }
        // Project onto the original local request identity when one is known;
        // a command originated elsewhere has no local row, so its durable
        // command id is the stable projection key. Such a handle is still
        // checked for a local answer session binding below.
        let request_id = local_request_id.unwrap_or_else(|| command_id.to_owned());
        let mut channel = self.ensure_channel(host, false).await?;
        let recovered = match commands
            .recover_command_by_id(
                host,
                &config.device_id,
                &channel,
                &request_id,
                command_id,
                false,
            )
            .await
        {
            Err(CoreError::StaleCommand { .. }) => {
                let stale_channel_id = channel.channel_id().to_owned();
                channel = self.ensure_channel_after(host, &stale_channel_id).await?;
                commands
                    .recover_command_by_id(
                        host,
                        &config.device_id,
                        &channel,
                        &request_id,
                        command_id,
                        false,
                    )
                    .await?
            }
            other => other?,
        };
        match recovered {
            RecoveredCommand::Outcome(handle) => {
                // This entry point recovers answer handles by command id; a
                // durable non-answer command must never surface through it.
                if handle.question_receipt.is_none() {
                    return Err(CoreError::Conflict(
                        "recovered command is not a question answer".into(),
                    ));
                }
                if local_session != Some(key.session_id.as_str()) {
                    // The Host found a durable answer handle, whose batch id
                    // matches whatever batch the caller supplied, but this
                    // profile cannot prove it belongs to `key.session_id`.
                    return Err(CoreError::UnknownResult);
                }
                Ok(Some(*handle))
            }
            RecoveredCommand::NotFound => Ok(None),
            RecoveredCommand::Pending => Err(CoreError::UnknownResult),
        }
    }

    /// A caller-supplied command ID allows a different client to explicitly
    /// cancel the accepted open answer without exposing its content.
    pub async fn answer_question_with_id(
        &self,
        key: &SessionKey,
        batch: &QuestionBatchInfo,
        answers: Vec<QuestionAnswer>,
        command_id: Option<&str>,
    ) -> CoreResult<CommandHandle> {
        self.authorized_session(key)?;
        if batch.session_id != key.session_id {
            return Err(CoreError::Conflict(
                "question batch belongs to another session".into(),
            ));
        }
        let phase = batch
            .phase_value()
            .filter(|phase| phase.is_answerable())
            .ok_or_else(|| CoreError::InvalidInput("question phase is not answerable".into()))?;
        if batch.content_unavailable {
            return Err(CoreError::payload_too_large(
                "Question detail exceeds the transport budget.",
            ));
        }
        if !batch.answerable || batch.source_epoch.is_empty() || batch.digest.len() != 32 {
            return Err(CoreError::InvalidInput(
                "question guard is unavailable".into(),
            ));
        }
        let host = key.host_id.as_str();
        // A caller-supplied command id can identify a durable command admitted
        // under an earlier request id. When this profile already recorded that
        // identity, a recovered Succeeded receipt can legitimately carry the
        // phase produced by the original attempt even though the re-read batch
        // has advanced since then.
        let retrying = match command_id {
            Some(id) => self.cache()?.request_id_for_command(id)?.is_some(),
            None => false,
        };
        let handle = self
            .control_with_id(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::AnswerQuestion(
                        whalerein_proto::AnswerQuestion {
                            session_id: batch.session_id.clone(),
                            batch_id: batch.batch_id.clone(),
                            source_epoch: batch.source_epoch.clone(),
                            expected_version: batch.version,
                            expected_digest: batch.digest.clone(),
                            expected_phase: wire_question_phase(phase),
                            answers: answers
                                .into_iter()
                                .map(|answer| whalerein_proto::QuestionAnswerItem {
                                    id: answer.id,
                                    selected: answer.selected,
                                    custom: answer.custom,
                                })
                                .collect(),
                        },
                    )),
                },
                command_id,
            )
            .await?;
        let handle = if matches!(
            handle.status,
            OnlineStatus::HostAccepted | OnlineStatus::Received
        ) {
            self.await_command_terminal(host, handle).await?
        } else {
            handle
        };
        if handle.status == OnlineStatus::Succeeded {
            let expected_receipt_phase = phase.receipt_phase();
            if !handle.question_receipt.as_ref().is_some_and(|receipt| {
                receipt.batch_id == batch.batch_id
                    && (receipt.phase == expected_receipt_phase
                        || (retrying
                            && matches!(
                                receipt.phase.as_str(),
                                "QUESTION_SETTLED" | "QUESTION_REPLY_QUEUED"
                            )))
            }) {
                return Err(CoreError::UnknownResult);
            }
        }
        Ok(handle)
    }

    /// Cancels an open pending question batch on the Host, notifying the Agent
    /// that the user dismissed the prompt.
    pub async fn cancel_question(
        &self,
        key: &SessionKey,
        batch: &QuestionBatchInfo,
    ) -> CoreResult<CommandHandle> {
        self.authorized_session(key)?;
        if batch.session_id != key.session_id {
            return Err(CoreError::Conflict(
                "question batch belongs to another session".into(),
            ));
        }
        if batch.phase_value() != Some(QuestionPhase::Open) {
            return Err(CoreError::Unsupported);
        }
        if !batch.answerable || batch.source_epoch.is_empty() || batch.digest.len() != 32 {
            return Err(CoreError::InvalidInput(
                "question guard is unavailable".into(),
            ));
        }
        let host = key.host_id.as_str();
        let handle = self
            .control_with_id(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::CancelQuestion(
                        whalerein_proto::CancelQuestion {
                            session_id: batch.session_id.clone(),
                            batch_id: batch.batch_id.clone(),
                            source_epoch: batch.source_epoch.clone(),
                            expected_version: batch.version,
                            expected_digest: batch.digest.clone(),
                        },
                    )),
                },
                None,
            )
            .await?;
        if matches!(
            handle.status,
            OnlineStatus::HostAccepted | OnlineStatus::Received
        ) {
            self.await_command_terminal(host, handle).await
        } else {
            Ok(handle)
        }
    }

    /// Requests cancellation of an in-flight open answer owned by this device.
    /// `false` does not establish the answer's outcome: it may have completed
    /// already or not yet reached the Host. Recover its command result instead.
    pub async fn cancel_question_answer(
        &self,
        key: &SessionKey,
        command_id: &str,
    ) -> CoreResult<bool> {
        self.authorized_session(key)?;
        if command_id.is_empty() {
            return Err(CoreError::InvalidInput(
                "session and command are required".into(),
            ));
        }
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let response = self
            .query(
                host,
                RequestPayload {
                    payload: Some(
                        whalerein_proto::request_payload::Payload::CancelQuestionAnswer(
                            whalerein_proto::CancelQuestionAnswer {
                                session_id: session_id.to_owned(),
                                command_id: command_id.to_owned(),
                            },
                        ),
                    ),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::QuestionCancelReceipt(result)) => {
                Ok(result.cancellation_requested)
            }
            _ => Err(CoreError::ProtocolIncompatible),
        }
    }

    pub async fn approve(
        &self,
        host_id: &str,
        approval_id: &str,
        expected_digest: &[u8],
        expected_version: i64,
    ) -> CoreResult<CommandHandle> {
        self.resolve_approval(
            host_id,
            approval_id,
            ApprovalDecision::Approve,
            expected_digest,
            expected_version,
        )
        .await
    }

    pub async fn reject(
        &self,
        host_id: &str,
        approval_id: &str,
        expected_digest: &[u8],
        expected_version: i64,
    ) -> CoreResult<CommandHandle> {
        self.resolve_approval(
            host_id,
            approval_id,
            ApprovalDecision::Reject,
            expected_digest,
            expected_version,
        )
        .await
    }

    async fn resolve_approval(
        &self,
        host_id: &str,
        approval_id: &str,
        decision: ApprovalDecision,
        expected_digest: &[u8],
        expected_version: i64,
    ) -> CoreResult<CommandHandle> {
        self.ensure_authorized_host(host_id)?;
        self.ensure_routing_version(host_id).await?;
        // Submit the decision directly in one round trip; Host Hub enforces
        // approval existence, Agent eligibility, version, and digest.
        let handle = self
            .control(
                host_id,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::ResolveApproval(
                        ResolveApproval {
                            approval_id: approval_id.to_owned(),
                            decision: decision as i32,
                            expected_digest: expected_digest.to_vec(),
                            expected_version,
                        },
                    )),
                },
            )
            .await
            .map_err(map_approval_error)?;
        if matches!(
            handle.status,
            OnlineStatus::HostAccepted | OnlineStatus::Received
        ) {
            self.await_command_terminal(host_id, handle)
                .await
                .map_err(map_approval_error)
        } else {
            Ok(handle)
        }
    }

    pub async fn interrupt(&self, key: &SessionKey) -> CoreResult<CommandHandle> {
        self.authorized_session(key)?;
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let handle = self
            .control(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::Interrupt(
                        Interrupt {
                            session_id: session_id.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        // Acceptance is not proof that the Agent stopped. Follow the accepted
        // command to its terminal receipt exactly as send does, so a slow Host
        // cannot make the client report success for an unconfirmed stop.
        let handle = if matches!(
            handle.status,
            OnlineStatus::HostAccepted | OnlineStatus::Received
        ) {
            match self.await_command_terminal(host, handle).await {
                Ok(handle) => handle,
                // An accepted stop whose terminal result cannot be read may
                // still have happened; it is unknown, never a success.
                Err(CoreError::Timeout) => return Err(CoreError::UnknownResult),
                Err(error) => return Err(error),
            }
        } else {
            handle
        };
        match handle.status {
            OnlineStatus::Succeeded => Ok(handle),
            // A terminal unknown/failed/rejected interrupt never confirms the
            // stop. Keep the command identity recoverable and report it.
            OnlineStatus::Unknown | OnlineStatus::HostAccepted | OnlineStatus::Received => {
                Err(CoreError::UnknownResult)
            }
            OnlineStatus::Failed | OnlineStatus::Rejected => Err(CoreError::HostRejected),
            OnlineStatus::HostOffline => Err(CoreError::HostOffline),
        }
    }

    /// Compute the canonical `whalerein/v2/approval` digest as hex for CLI
    /// comparison.
    ///
    /// This is an alias of [`Self::approval_digest_v2_hex`]: both helpers call
    /// [`crate::security::approval_digest`], the single canonical value bound
    /// by the checked-in approval-digest vectors.
    #[allow(clippy::too_many_arguments)]
    pub fn approval_digest_hex(
        &self,
        approval_id: &str,
        session_id: &str,
        tool_name: &str,
        call_id: &str,
        reason: &str,
        review_action: &str,
        review_target: &str,
        review_impact: &str,
        review_availability: &str,
        version: i64,
        expires_at_unix_ms: i64,
    ) -> String {
        hex::encode(crate::security::approval_digest(
            approval_id,
            session_id,
            tool_name,
            call_id,
            reason,
            review_action,
            review_target,
            review_impact,
            review_availability,
            version,
            expires_at_unix_ms,
        ))
    }

    /// Public routed-approval digest over Hub-issued approval and session ids.
    ///
    /// Clients compute this from the displayed facts to verify a routed
    /// approval. The displayed review facts are part of the canonical value,
    /// so a changed target or impact invalidates a decision made after review.
    /// The explicit `v2` name is retained for callers; there is no separate
    /// legacy reviewed-facts value.
    #[allow(clippy::too_many_arguments)]
    pub fn approval_digest_v2_hex(
        &self,
        approval_id: &str,
        session_id: &str,
        tool_name: &str,
        call_id: &str,
        reason: &str,
        review_action: &str,
        review_target: &str,
        review_impact: &str,
        review_availability: &str,
        version: i64,
        expires_at_unix_ms: i64,
    ) -> String {
        hex::encode(crate::security::approval_digest(
            approval_id,
            session_id,
            tool_name,
            call_id,
            reason,
            review_action,
            review_target,
            review_impact,
            review_availability,
            version,
            expires_at_unix_ms,
        ))
    }
}

/// Normalize Host-reported approval digest mismatches across both synchronous
/// control responses and asynchronous terminal command settlements.
fn map_approval_error(error: CoreError) -> CoreError {
    if error.code() == "payload_digest_mismatch" {
        CoreError::ApprovalDigestMismatch
    } else {
        error
    }
}

/// Deny an operation this client has not classified before any dispatch.
///
/// New routed operations are added to the classification set explicitly. An
/// empty payload is the only representable unclassified request, and it must
/// never reach a Host.
fn require_classified_payload(payload: &RequestPayload) -> CoreResult<()> {
    if payload.payload.is_none() {
        return Err(CoreError::Unsupported);
    }
    Ok(())
}
