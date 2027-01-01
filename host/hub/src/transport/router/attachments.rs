//! Attachment streams, authorized object reads and cached-object cleanup.

use super::*;

/// Keeps one shared materialization and its gauge alive until every caller
/// leaves, including callers dropped by cancellation.
struct AttachmentFlightGuard<'a> {
    flights: &'a Mutex<HashMap<String, AttachmentFlightEntry>>,
    metrics: &'a AttachmentMetrics,
    key: String,
    flight: Arc<AttachmentFlight>,
}

impl Drop for AttachmentFlightGuard<'_> {
    fn drop(&mut self) {
        let mut flights = self
            .flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = flights.get_mut(&self.key) else {
            return;
        };
        if !Arc::ptr_eq(&entry.flight, &self.flight) {
            return;
        }
        entry.waiters = entry.waiters.saturating_sub(1);
        if entry.waiters == 0 {
            flights.remove(&self.key);
            self.metrics.flight_finished();
        }
    }
}

impl HostRouter {
    pub(super) async fn attachment_open(
        &self,
        device: &DeviceId,
        channel_id: &str,
        trace_id: &str,
        open: whalerein_proto::OpenAttachment,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        if open.attachment_ref.len() > whalerein_proto::IdKind::Attachment.max_bytes() {
            return Err((
                ErrorCode::InvalidArgument,
                "attachment reference is too large".into(),
            ));
        }
        let session = open.session.clone().ok_or((
            ErrorCode::InvalidArgument,
            "attachment session is missing".into(),
        ))?;
        let public_session = PublicSessionId::from_hex(&session.session_id).map_err(|_| {
            (
                ErrorCode::InvalidArgument,
                "attachment session is invalid".into(),
            )
        })?;
        // Both the cache-hit and the materialize path run this exact check. A
        // cached object must never outlive a revoked grant, a deleted session,
        // an unchecked instance, hidden inventory or withdrawn shared-store
        // consent. A transiently unavailable instance or stale session only
        // rejects the open; it does not invalidate the object.
        let (binding, _grant, instance, _target_session, _attached) = match self
            .hub
            .attachment_target(device, &session.session_id)
            .await
        {
            Ok(target) => target,
            Err(error) => {
                // Permanent authorization loss (the instance is no longer
                // checked, inventory visibility or shared-store consent
                // changed, or the session is gone) releases the cached
                // objects and fences the conversation scope before
                // rejecting the open.
                //
                // Transient target failures are different: an offline
                // instance or a temporarily stale session says nothing
                // about whether the cached object is still authorized.
                // Evicting it would turn a short agent restart into a
                // cache-wide invalidation, so those errors only reject
                // this open.
                if matches!(
                    error,
                    HubError::NotChecked | HubError::ScopeDenied | HubError::SessionNotFound
                ) {
                    self.delete_session_attachments(&session.session_id).await;
                }
                return Err(hub_error(error));
            }
        };
        let instance = instance.public_id;
        let scope =
            self.attachment_scope(device.as_str(), Some(&public_session), Some(&instance))?;
        debug_assert_eq!(scope.authority, binding.authority.as_str());
        let native_ref = crate::transport::attachment_handle::open(
            &self.identity,
            &open.attachment_ref,
            &scope,
            crate::util::now_unix_ms(),
        )
        .map_err(|error| match error {
            crate::transport::attachment_handle::AttachmentHandleError::Expired => {
                (ErrorCode::Expired, "attachment handle has expired".into())
            }
            _ => (ErrorCode::NotFound, "attachment handle is invalid".into()),
        })?;

        // A history entry that carries native byte metadata is enough to name
        // the object. Look it up before opening a native handle so the common
        // cache hit never touches the adapter at all.
        if native_ref.bytes.is_some() {
            let cache_key = attachment_cache_key(
                &self.host_id,
                &scope.authority,
                &instance,
                &session.session_id,
                device.as_str(),
                &native_ref,
                native_ref.bytes.unwrap_or_default(),
            );
            if let Some(metadata) = self
                .cached_attachment_for(
                    &scope.authority,
                    &cache_key,
                    &session,
                    &open.attachment_ref,
                    device,
                    trace_id,
                )
                .await?
            {
                return Ok(attachment_open_response(metadata));
            }
        }

        // One flight per native attachment occurrence: concurrent opens for the
        // same attachment share one native open, spool and Access upload even
        // when each carries a freshly sealed handle.
        let flight_key = attachment_flight_key(
            &self.host_id,
            &scope.authority,
            &instance,
            &session.session_id,
            device.as_str(),
            &native_ref,
        );
        let flight = {
            let mut flights = self
                .attachment_flights
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match flights.get_mut(&flight_key) {
                Some(existing) => {
                    existing.waiters += 1;
                    Arc::clone(&existing.flight)
                }
                None => {
                    let flight = Arc::new(AttachmentFlight::new());
                    flights.insert(
                        flight_key.clone(),
                        AttachmentFlightEntry {
                            flight: Arc::clone(&flight),
                            waiters: 1,
                        },
                    );
                    self.metrics.flight_started();
                    flight
                }
            }
        };
        let _flight = AttachmentFlightGuard {
            flights: &self.attachment_flights,
            metrics: &self.metrics,
            key: flight_key,
            flight: Arc::clone(&flight),
        };
        let result = flight
            .get_or_init(|| async {
                self.materialize_attachment(
                    device,
                    channel_id,
                    &scope.authority,
                    &instance,
                    &session,
                    &open.attachment_ref,
                    &native_ref,
                    trace_id,
                )
                .await
            })
            .await
            .clone();
        let mut metadata = result?;
        metadata.session = Some(session);
        metadata.attachment_ref = open.attachment_ref;
        Ok(attachment_open_response(metadata))
    }

    /// Return one attachment object, using the durable cache when possible.
    #[allow(clippy::too_many_arguments)]
    async fn materialize_attachment(
        &self,
        device: &DeviceId,
        channel_id: &str,
        authority: &str,
        instance: &str,
        session: &whalerein_proto::SessionKey,
        attachment_ref: &str,
        native_ref: &crate::NativeAttachmentRef,
        trace_id: &str,
    ) -> Result<whalerein_proto::AttachmentMetadata, (ErrorCode, String)> {
        // The pre-flight lookup normally covers byte-bearing handles. Repeat it
        // inside the flight so a concurrent winner that populated the cache in
        // between is reused instead of uploading a duplicate.
        if native_ref.bytes.is_some() {
            let cache_key = attachment_cache_key(
                &self.host_id,
                authority,
                instance,
                &session.session_id,
                device.as_str(),
                native_ref,
                native_ref.bytes.unwrap_or_default(),
            );
            if let Some(metadata) = self
                .cached_attachment_for(
                    authority,
                    &cache_key,
                    session,
                    attachment_ref,
                    device,
                    trace_id,
                )
                .await?
            {
                return Ok(metadata);
            }
        }

        let opened = self
            .hub
            .attachment_open(device, &session.session_id, native_ref)
            .await
            .map_err(hub_error)?;
        let mut guard = OpenAttachmentGuard::new(Arc::clone(&self.hub), device, &opened.handle);
        let cache_key = attachment_cache_key(
            &self.host_id,
            authority,
            instance,
            &session.session_id,
            device.as_str(),
            native_ref,
            opened.size,
        );
        // A handle without native byte metadata only reveals the cache identity
        // after the open. Close it immediately on a hit so no native handle
        // outlives the request.
        if let Some(metadata) = self
            .cached_attachment_for(
                authority,
                &cache_key,
                session,
                attachment_ref,
                device,
                trace_id,
            )
            .await?
        {
            guard.close(false).await;
            return Ok(metadata);
        }
        self.metrics.cache_miss();
        let mut key = [0u8; 32];
        let mut nonce = [0u8; 7];
        crate::util::fill_random(&mut key);
        crate::util::fill_random(&mut nonce);
        let max_bytes = self.attachment_max_bytes.load(Ordering::Relaxed);
        // Every fallible step stays inside this block. The guard is closed once
        // after the block settles, on both the success and the error path.
        let spooled = async {
            let access = self.access().ok_or((
                ErrorCode::Unavailable,
                "attachment object transport is not configured".into(),
            ))?;
            // The declared size can come from the opened handle or the history
            // entry. A zero value means unknown; the first pull's total size is
            // the last trustworthy source before spooling starts.
            let mut chunk = self
                .hub
                .attachment_pull(
                    device,
                    &opened.handle,
                    0,
                    self.attachment_native_chunk_bytes,
                )
                .await
                .map_err(hub_error)?;
            let declared = if opened.size > 0 {
                Some(opened.size)
            } else {
                native_ref.bytes.filter(|bytes| *bytes > 0)
            };
            let expected = declared.or_else(|| (chunk.total_size > 0).then_some(chunk.total_size));
            if let Some(expected) = expected {
                if expected > max_bytes {
                    return Err((
                        ErrorCode::PayloadTooLarge,
                        "attachment exceeds the Host size limit".into(),
                    ));
                }
            } else if !chunk.data.is_empty() {
                return Err((
                    ErrorCode::PayloadDigestMismatch,
                    "attachment size is unknown".into(),
                ));
            }
            // AAD is bound to the plaintext byte count Core will use. The
            // expected count is verified against the spooled bytes below, so a
            // wrong declaration can never produce a cacheable object.
            let aad = attachment_aad(&nonce, expected.unwrap_or(0));
            let spool_dir = self.spool_dir.clone();
            #[cfg(test)]
            let fail_writes = self.spool_fail_next.swap(false, Ordering::SeqCst);
            let mut spooler = attachment_disk("attachment spool failed", move || {
                #[allow(unused_mut)]
                let mut spooler = crate::transport::attachment_spool::Spooler::create_in(
                    &spool_dir, &key, &nonce, &aad,
                )?;
                #[cfg(test)]
                if fail_writes {
                    spooler.fail_writes()?;
                }
                Ok(spooler)
            })
            .await?;
            let mut plaintext_bytes = 0u64;
            loop {
                plaintext_bytes = plaintext_bytes
                    .checked_add(chunk.data.len() as u64)
                    .ok_or((ErrorCode::Internal, "attachment size overflow".into()))?;
                if plaintext_bytes > max_bytes {
                    return Err((
                        ErrorCode::PayloadTooLarge,
                        "attachment exceeds the Host size limit".into(),
                    ));
                }
                let chunk_bytes = chunk.data.len() as u64;
                let data = chunk.data;
                spooler = attachment_disk("attachment spool write failed", move || {
                    spooler.push(&data)?;
                    Ok(spooler)
                })
                .await?;
                if chunk.final_chunk {
                    break;
                }
                if chunk_bytes == 0 {
                    return Err((ErrorCode::Internal, "attachment made no progress".into()));
                }
                let offset = chunk
                    .offset
                    .checked_add(chunk_bytes)
                    .ok_or((ErrorCode::Internal, "attachment offset overflow".into()))?;
                chunk = self
                    .hub
                    .attachment_pull(
                        device,
                        &opened.handle,
                        offset,
                        self.attachment_native_chunk_bytes,
                    )
                    .await
                    .map_err(hub_error)?;
            }
            let spooled =
                attachment_disk("attachment spool finish failed", move || spooler.finish()).await?;
            if let Some(expected) = expected {
                if spooled.plaintext_bytes != expected {
                    return Err((
                        ErrorCode::PayloadDigestMismatch,
                        "attachment size does not match its declaration".into(),
                    ));
                }
            }
            Ok::<_, (ErrorCode, String)>((spooled, access))
        }
        .await;
        guard.close(false).await;
        let (spooled, access) = spooled?;
        // Access, the returned metadata and the durable cache row share one
        // effective expiry. Access rejects an expiry beyond its configured
        // retention instead of silently shortening it.
        let expires_at = crate::util::now_unix_ms() + self.attachment_ttl_ms;
        // One stable key per attachment object. Access's wire field still calls
        // this `partId`, but the Host models one object rather than a part.
        let attachment_object_key = hex::encode(sha256_bytes(attachment_ref.as_bytes()));
        let uploaded = access
            .upload_attachment_file(
                spooled.file(),
                spooled.ciphertext_bytes,
                &spooled.ciphertext_sha256,
                &self.host_id,
                device.as_str(),
                &session.session_id,
                channel_id,
                &attachment_object_key,
                expires_at,
                trace_id,
                &self.identity,
            )
            .await;
        let plaintext_bytes = spooled.plaintext_bytes;
        let plaintext_sha256 = spooled.plaintext_sha256;
        let _ = tokio::task::spawn_blocking(move || drop(spooled)).await;
        let object = uploaded.map_err(|error| {
            self.metrics.upload_failure(match error {
                AccessError::Transport(_) => UploadFailureReason::Transport,
                AccessError::Rejected { .. }
                | AccessError::InvalidBody
                | AccessError::BodyTooLarge
                | AccessError::BodyMismatch => UploadFailureReason::Rejected,
            });
            (
                ErrorCode::Unavailable,
                "attachment object upload failed".into(),
            )
        })?;
        let metadata = whalerein_proto::AttachmentMetadata {
            session: Some(session.clone()),
            attachment_ref: attachment_ref.to_string(),
            media_type: crate::transport::attachment_media::normalize_media_type(
                &opened.media_type,
            ),
            name: opened.name,
            size: plaintext_bytes,
            policy: Some(attachment_policy(plaintext_bytes)),
            transfer_id: hex::encode(crate::util::random_bytes(16)),
            expires_at_unix_ms: expires_at,
            object: Some(whalerein_proto::AttachmentObject {
                object: Some(object),
                key: key.to_vec(),
                nonce: nonce.to_vec(),
                plaintext_sha256: plaintext_sha256.to_vec(),
                plaintext_bytes,
            }),
        };
        // The object is already uploaded and readable; failing to persist the
        // cache entry only costs one future re-upload.
        self.persist_attachment_object(
            authority,
            &cache_key,
            device.as_str(),
            &session.session_id,
            &metadata,
            &key,
            expires_at,
        );
        Ok(metadata)
    }

    /// Load one durable cache entry, prove the Access object still exists and
    /// restamp it for the current open.
    ///
    /// `404` and `409` are definitive deaths: the old Access object is deleted,
    /// the local row is removed only if it still names that exact object, and
    /// the caller re-materializes. Provider/network failures are retried a
    /// bounded number of times and then fail closed with `Unavailable`; a
    /// transient outage must never be converted into serving a stale reference.
    #[allow(clippy::too_many_arguments)]
    async fn cached_attachment_for(
        &self,
        authority: &str,
        cache_key: &str,
        session: &whalerein_proto::SessionKey,
        attachment_ref: &str,
        device: &DeviceId,
        trace_id: &str,
    ) -> Result<Option<whalerein_proto::AttachmentMetadata>, (ErrorCode, String)> {
        let mut metadata = match self.cached_attachment(authority, cache_key) {
            AttachmentCacheLookup::Hit(metadata) => *metadata,
            AttachmentCacheLookup::Dead { object_id, reason } => {
                self.evict_dead_attachment(
                    authority,
                    cache_key,
                    object_id.as_deref(),
                    device,
                    trace_id,
                    reason,
                )
                .await;
                return Ok(None);
            }
            AttachmentCacheLookup::Miss => return Ok(None),
        };
        let Some(object_id) = metadata
            .object
            .as_ref()
            .and_then(|object| object.object.as_ref())
            .map(|reference| reference.object_id.clone())
            .filter(|object_id| !object_id.is_empty())
        else {
            self.evict_dead_attachment(
                authority,
                cache_key,
                None,
                device,
                trace_id,
                "missing object reference",
            )
            .await;
            return Ok(None);
        };
        if let Some(access) = self.access() {
            let outcome = self
                .verify_attachment_with_cache(&access, &object_id, device, trace_id)
                .await?;
            match outcome {
                VerifyOutcome::Found => {}
                VerifyOutcome::Missing => {
                    self.evict_dead_attachment(
                        authority,
                        cache_key,
                        Some(&object_id),
                        device,
                        trace_id,
                        "verify missing",
                    )
                    .await;
                    return Ok(None);
                }
                VerifyOutcome::Mismatch => {
                    self.evict_dead_attachment(
                        authority,
                        cache_key,
                        Some(&object_id),
                        device,
                        trace_id,
                        "verify mismatch",
                    )
                    .await;
                    return Ok(None);
                }
            }
        }
        // Core rejects metadata whose session or reference differs from the
        // request, and a fresh history read always carries a fresh sealed
        // reference.
        metadata.session = Some(session.clone());
        metadata.attachment_ref = attachment_ref.to_string();
        // A row written by an older build may carry an empty or parameterized
        // media type. Normalize on the way out too so a cache hit can never
        // reproduce the permanent Core failure.
        metadata.media_type =
            crate::transport::attachment_media::normalize_media_type(&metadata.media_type);
        self.metrics.cache_hit();
        Ok(Some(metadata))
    }

    /// Verify one object once per short TTL window, with bounded retries for
    /// transport and 5xx failures.
    async fn verify_attachment_with_cache(
        &self,
        access: &crate::transport::access::AccessClient,
        object_id: &str,
        device: &DeviceId,
        trace_id: &str,
    ) -> Result<VerifyOutcome, (ErrorCode, String)> {
        let now = crate::util::now_unix_ms();
        if let Some(outcome) = self.verify_cache.get(object_id, now) {
            return Ok(outcome);
        }
        let mut last_error = None;
        for attempt in 0..3 {
            match access
                .verify_attachment_object(
                    object_id,
                    &self.host_id,
                    device.as_str(),
                    trace_id,
                    &self.identity,
                )
                .await
            {
                Ok(outcome) => {
                    match outcome {
                        VerifyOutcome::Found => self.metrics.verify_found(),
                        VerifyOutcome::Missing | VerifyOutcome::Mismatch => {
                            self.metrics.verify_missing()
                        }
                    }
                    self.verify_cache
                        .insert(object_id, outcome, crate::util::now_unix_ms());
                    return Ok(outcome);
                }
                Err(error) => {
                    last_error = Some(error);
                    if attempt < 2 {
                        tokio::time::sleep(std::time::Duration::from_millis(
                            50 * (attempt as u64 + 1),
                        ))
                        .await;
                    }
                }
            }
        }
        let label = last_error
            .as_ref()
            .map(Self::access_error_label)
            .unwrap_or("unknown");
        self.metrics.verify_error();
        logging::warn(
            LogFields::new("attachment", "verify_failed_closed")
                .with_error_code("attachment_verify_unavailable"),
            &format!(
                "attachment verify failed closed object={} class={label}",
                Self::object_label(object_id)
            ),
        );
        Err((
            ErrorCode::Unavailable,
            "attachment object verification is unavailable".into(),
        ))
    }

    /// Delete one dead cache object and its local row.
    ///
    /// The Access delete is best effort: a concurrent cleanup may already have
    /// removed the object, and a provider failure must not stop the local row
    /// from being dropped so the next open re-materializes.
    #[allow(clippy::too_many_arguments)]
    async fn evict_dead_attachment(
        &self,
        authority: &str,
        cache_key: &str,
        object_id: Option<&str>,
        device: &DeviceId,
        trace_id: &str,
        reason: &str,
    ) {
        if let Some(object_id) = object_id.filter(|object_id| !object_id.is_empty()) {
            self.metrics.reupload();
            // A verify-derived negative result is exactly what suppresses an
            // immediate second verify of a still-referenced dead object. Only
            // other evictions (corrupt row, explicit invalidation) forget it.
            if !matches!(reason, "verify missing" | "verify mismatch") {
                self.verify_cache.invalidate(object_id);
            }
            if let Some(access) = self.access() {
                if let Err(error) = access
                    .delete_attachment_object(
                        object_id,
                        &self.host_id,
                        device.as_str(),
                        trace_id,
                        &self.identity,
                    )
                    .await
                {
                    logging::warn(
                        LogFields::new("attachment", "object_delete_failed")
                            .with_error_code("attachment_object_delete_failed"),
                        &format!(
                            "attachment delete failed object={} class={}",
                            Self::object_label(object_id),
                            Self::access_error_label(&error)
                        ),
                    );
                }
            }
        }
        // Conditional on the exact object generation: a verify result for an
        // old object must never delete a row another open just wrote.
        let deleted = match object_id.filter(|object_id| !object_id.is_empty()) {
            Some(object_id) => self
                .hub
                .store()
                .delete_attachment_object_versioned(authority, cache_key, object_id)
                .unwrap_or(false),
            None => self
                .hub
                .store()
                .delete_attachment_object(authority, cache_key)
                .is_ok(),
        };
        logging::info(
            LogFields::new("attachment", "cache_evicted"),
            &format!(
                "attachment cache evicted key={} object={} reason={reason} deleted={deleted}",
                Self::cache_key_label(cache_key),
                object_id.map(Self::object_label).unwrap_or_default()
            ),
        );
    }

    fn cached_attachment(&self, authority: &str, cache_key: &str) -> AttachmentCacheLookup {
        let store = self.hub.store();
        let now = crate::util::now_unix_ms();
        let row = match store.attachment_object(authority, cache_key, now) {
            Ok(Some(row)) => row,
            Ok(None) => return AttachmentCacheLookup::Miss,
            Err(error) => {
                logging::warn(
                    LogFields::new("attachment", "cache_read_failed")
                        .with_error_code("attachment_cache_read_failed"),
                    &format!(
                        "attachment cache read failed key={} error={error}",
                        Self::cache_key_label(cache_key)
                    ),
                );
                return AttachmentCacheLookup::Miss;
            }
        };
        let object_id = Some(row.object_id.clone()).filter(|object_id| !object_id.is_empty());
        let key = match crate::transport::attachment_object::open_key(
            &self.identity,
            cache_key,
            &row.key_sealed,
        ) {
            Ok(key) => key,
            Err(_) => {
                return AttachmentCacheLookup::Dead {
                    object_id,
                    reason: "sealed key",
                };
            }
        };
        let metadata = match crate::transport::attachment_object::open_metadata(
            &self.identity,
            cache_key,
            &row.object_id,
            &row.metadata,
            key,
        ) {
            Ok(metadata) => metadata,
            Err(_) => {
                return AttachmentCacheLookup::Dead {
                    object_id,
                    reason: "sealed metadata",
                };
            }
        };
        // The row lifetime and the referenced Access object lifetime are
        // normally identical. Re-check the reference itself so a row written by
        // an older version can never hand out an already expired object.
        let payload_expires_at = metadata
            .object
            .as_ref()
            .and_then(|object| object.object.as_ref())
            .map(|reference| reference.expires_at_unix_ms);
        let payload_expired = payload_expires_at.is_none_or(|expires| expires <= now);
        if metadata.expires_at_unix_ms <= now || payload_expired {
            return AttachmentCacheLookup::Dead {
                object_id,
                reason: "expired",
            };
        }
        // A cache hit that leaves the client less than the safety margin has no
        // usable download budget. Re-materialize now instead of handing out an
        // object that expires mid-fetch.
        let remaining = row
            .expires_at_unix_ms
            .min(metadata.expires_at_unix_ms)
            .min(payload_expires_at.unwrap_or(i64::MAX))
            .saturating_sub(now);
        if remaining <= self.attachment_min_remaining_ms {
            return AttachmentCacheLookup::Dead {
                object_id,
                reason: "near expiry",
            };
        }
        AttachmentCacheLookup::Hit(Box::new(metadata))
    }

    /// Stable, bounded log label for one cache key. The raw key is a digest of
    /// native identifiers and never appears in logs.
    fn cache_key_label(cache_key: &str) -> String {
        hex::encode(&sha256_bytes(cache_key.as_bytes())[..8])
    }

    /// Bounded log label for one Access object id.
    fn object_label(object_id: &str) -> String {
        object_id.chars().take(16).collect()
    }

    /// A stable, identifier-free label for one failed verify attempt. The raw
    /// transport error can contain the provider URL, so only its class is logged.
    pub(super) fn access_error_label(
        error: &crate::transport::access::AccessError,
    ) -> &'static str {
        use crate::transport::access::AccessError;
        match error {
            AccessError::Transport(_) => "transport",
            AccessError::Rejected { .. } => "rejected",
            AccessError::InvalidBody => "invalid body",
            AccessError::BodyTooLarge => "body too large",
            AccessError::BodyMismatch => "body mismatch",
        }
    }

    /// Run one attachment maintenance pass with an injected clock.
    ///
    /// The background loop calls this hourly; tests and operational tooling can
    /// call it directly with a deterministic `now`.
    pub async fn run_attachment_maintenance_at(&self, now_unix_ms: i64) {
        attachment_maintenance_once(&self.hub, now_unix_ms, &self.metrics, false).await;
    }

    /// Test-only: make the next spool write fail like a full disk.
    #[cfg(test)]
    pub(crate) fn fail_next_spool_writes(&self) {
        self.spool_fail_next.store(true, Ordering::SeqCst);
    }

    /// Test-only: lower the local admission limit without touching the
    /// process environment (which is shared by parallel tests).
    #[cfg(test)]
    pub(crate) fn set_attachment_max_bytes_for_test(&self, max_bytes: u64) {
        self.attachment_max_bytes.store(max_bytes, Ordering::SeqCst);
    }

    /// Delete every cached object bound to one conversation and, when any
    /// cached row was actually removed, fence the scope at Access.
    ///
    /// Called when a session is deleted or revoked and when inventory
    /// visibility or shared-store consent is lost. Object deletion and fence
    /// are both best effort with structured logging; the local rows are always
    /// removed first so a dead scope is never served from this Host again.
    ///
    /// The fence is conditional on this call having removed at least one row.
    /// A session with no cached objects has nothing to protect: the caller is
    /// often an `attachment_open` for an unknown or unauthorized session id,
    /// and fencing those would let any reader create one indefinite Access
    /// fence row per arbitrary id. When rows do exist, the local delete decides
    /// the fence even if the Access object delete failed, because the row is
    /// gone from this Host either way.
    pub async fn delete_session_attachments(&self, session_id: &str) -> usize {
        // A closed (deleted or revoked) conversation must not keep staged
        // prompt files: the Agent can never read them again. The session
        // directory is removed even when no attachment object was cached so a
        // file staged for a send that then failed cannot outlive the session.
        let staged =
            crate::transport::staging::remove_session(&self.hub.config().state_dir, session_id);
        if staged > 0 {
            logging::info(
                LogFields::new("attachment", "staging_released"),
                &format!("staged prompt files released files={staged}"),
            );
        }
        let Some(binding) = self.hub.authority() else {
            return 0;
        };
        let authority = binding.authority.as_str();
        let rows = self
            .hub
            .store()
            .attachment_objects_for_session(authority, session_id)
            .unwrap_or_default();
        let removed = self.purge_attachment_rows(&rows).await;
        if removed > 0 {
            self.fence_attachment_scope(session_id).await;
            logging::info(
                LogFields::new("attachment", "scope_released"),
                &format!(
                    "attachment scope released session={} rows={removed}",
                    Self::cache_key_label(session_id)
                ),
            );
        }
        removed
    }

    /// Delete every cached object bound to one device, used when a grant is
    /// revoked.
    ///
    /// Only the revoked device's rows and Access objects are released. The
    /// shared conversation scope is deliberately left unfenced: Access commits
    /// the grant revocation before notifying this Host and enforces ownership
    /// per object, so fencing the scope would add no protection for the revoked
    /// device while invalidating other devices' cached objects in the same
    /// conversation.
    pub async fn delete_device_attachments(&self, device_id: &str) -> usize {
        let Some(binding) = self.hub.authority() else {
            return 0;
        };
        let removed = purge_device_attachments_with(
            &self.hub,
            &binding.authority,
            self.access().as_ref(),
            &self.identity,
            &self.host_id,
            device_id,
            &self.verify_cache,
        )
        .await;
        if removed > 0 {
            logging::info(
                LogFields::new("attachment", "device_released"),
                &format!(
                    "attachment device released device={} rows={removed}",
                    Self::cache_key_label(device_id)
                ),
            );
        }
        removed
    }

    async fn purge_attachment_rows(&self, rows: &[crate::store::AttachmentObjectRow]) -> usize {
        let Some(binding) = self.hub.authority() else {
            return 0;
        };
        purge_attachment_rows_with(
            &self.hub,
            &binding.authority,
            self.access().as_ref(),
            &self.identity,
            &self.host_id,
            rows,
            &self.verify_cache,
        )
        .await
    }

    async fn fence_attachment_scope(&self, scope: &str) {
        let Some(access) = self.access() else {
            return;
        };
        if let Err(error) = access
            .fence_attachment_scope(&self.host_id, scope, &self.identity)
            .await
        {
            logging::warn(
                LogFields::new("attachment", "fence_failed")
                    .with_error_code("attachment_fence_failed"),
                &format!(
                    "attachment fence failed scope={} class={}",
                    Self::cache_key_label(scope),
                    Self::access_error_label(&error)
                ),
            );
        }
    }

    /// Drop one durable attachment object cache entry.
    ///
    /// This is the single invalidation path for a cache entry that may no
    /// longer be trustworthy. It is deliberately narrow: it only removes the
    /// Host's local row; it never deletes the Access/COS object, because a
    /// second device may still be reading it or a retry may still be in
    /// flight.
    ///
    /// [`cached_attachment_for`](Self::cached_attachment_for) calls this after
    /// the provider-backed verify route answers `404`. That route proves the
    /// object is gone without presigning a download, so the next open
    /// re-materializes it.
    ///
    /// Returns `false` only when the Host has no active authority or the store
    /// rejected the delete.
    pub fn invalidate_attachment_cache(&self, cache_key: &str) -> bool {
        let Some(binding) = self.hub.authority() else {
            return false;
        };
        let authority = binding.authority.as_str();
        if let Ok(Some(row)) =
            self.hub
                .store()
                .attachment_object(authority, cache_key, crate::util::now_unix_ms())
        {
            if !row.object_id.is_empty() {
                self.verify_cache.invalidate(&row.object_id);
            }
        }
        self.invalidate_attachment_cache_at(authority, cache_key, None)
    }

    /// Delete one local cache row, optionally only when it still names the
    /// expected Access object generation.
    pub(super) fn invalidate_attachment_cache_at(
        &self,
        authority: &str,
        cache_key: &str,
        object_id: Option<&str>,
    ) -> bool {
        match object_id.filter(|object_id| !object_id.is_empty()) {
            Some(object_id) => self
                .hub
                .store()
                .delete_attachment_object_versioned(authority, cache_key, object_id)
                .unwrap_or(false),
            None => self
                .hub
                .store()
                .delete_attachment_object(authority, cache_key)
                .is_ok(),
        }
    }

    /// Test-only: expire one cache row without waiting for its real TTL.
    #[cfg(test)]
    pub(crate) fn set_attachment_cache_expiry(
        &self,
        authority: &str,
        cache_key: &str,
        expires_at_unix_ms: i64,
    ) {
        let _ =
            self.hub
                .store()
                .set_attachment_object_expiry(authority, cache_key, expires_at_unix_ms);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn persist_attachment_object(
        &self,
        authority: &str,
        cache_key: &str,
        device_id: &str,
        session_id: &str,
        metadata: &whalerein_proto::AttachmentMetadata,
        key: &[u8; 32],
        expires_at_unix_ms: i64,
    ) {
        let object_id = metadata
            .object
            .as_ref()
            .and_then(|object| object.object.as_ref())
            .map(|reference| reference.object_id.clone())
            .unwrap_or_default();
        let sealed = match crate::transport::attachment_object::seal_metadata(
            &self.identity,
            cache_key,
            &object_id,
            metadata,
        ) {
            Ok(sealed) => sealed,
            Err(_) => {
                logging::warn(
                    LogFields::new("attachment", "metadata_seal_failed")
                        .with_error_code("attachment_metadata_unavailable"),
                    &format!(
                        "attachment cache metadata seal failed key={}",
                        Self::cache_key_label(cache_key)
                    ),
                );
                return;
            }
        };
        let row = crate::store::AttachmentObjectRow {
            cache_key: cache_key.to_string(),
            object_id,
            device_id: device_id.to_string(),
            session_id: session_id.to_string(),
            metadata: sealed,
            key_sealed: crate::transport::attachment_object::seal_key(
                &self.identity,
                cache_key,
                key,
            ),
            expires_at_unix_ms,
        };
        let _ = self.hub.store().upsert_attachment_object(authority, &row);
    }
}
